#!/usr/bin/env bash
# Exercise the required artifact policy. The list came from release.yml, which
# was removed together with the other GitHub Actions workflows.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
tmp_base=$(cd -- "${TMPDIR:-/tmp}" && pwd)
fixture=$(mktemp -d "$tmp_base/hyperdu-artifact-test.XXXXXXXX")
case "$fixture" in "$tmp_base"/hyperdu-artifact-test.*) ;; *) exit 1 ;; esac
trap 'rm -rf -- "$fixture"' EXIT
mkdir -p "$fixture/scripts/package" "$fixture/dist"
cp "$root/scripts/package/report_artifacts.sh" "$fixture/scripts/package/"
required=(
    --required 'hyperdu-linux-x86_64-generic.zip'
    --required 'hyperdu-gui-linux-x86_64-generic.zip'
    --required 'hyperdu_*.deb'
    --required 'hyperdu-gui_*.deb'
    --required 'hyperdu-windows-x86_64-generic.zip'
    --required 'hyperdu-gui-windows-x86_64-generic.zip'
    --required 'hyperdu-windows-x86_64-generic.exe'
    --required 'hyperdu-gui-windows-x86_64-generic.exe'
    --required 'hyperdu-windows-x86_64-generic.msi'
    --required 'hyperdu-gui-windows-x86_64-generic.msi'
)
cli_deb=hyperdu_0.5.0-beta.2_amd64.deb
gui_deb=hyperdu-gui_0.5.0-beta.2_amd64.deb
cli_msi=hyperdu-windows-x86_64-generic.msi
gui_msi=hyperdu-gui-windows-x86_64-generic.msi
# Both MSIs are checked below the same way
# the DEBs are: v0.5.0-beta.2 shipped without either and the job stayed green.
touch "$fixture/dist/hyperdu-linux-x86_64-generic.zip" \
      "$fixture/dist/hyperdu-gui-linux-x86_64-generic.zip" \
      "$fixture/dist/$cli_deb" "$fixture/dist/$gui_deb" \
      "$fixture/dist/hyperdu-windows-x86_64-generic.zip" \
      "$fixture/dist/hyperdu-gui-windows-x86_64-generic.zip" \
      "$fixture/dist/hyperdu-windows-x86_64-generic.exe" \
      "$fixture/dist/hyperdu-gui-windows-x86_64-generic.exe" \
      "$fixture/dist/$cli_msi" "$fixture/dist/$gui_msi"
run_report() {
    GITHUB_STEP_SUMMARY= bash "$fixture/scripts/package/report_artifacts.sh" \
        "${required[@]}" > "$fixture/result.log" 2>&1
}
run_report || { cat "$fixture/result.log"; exit 1; }
for missing in "$cli_deb" "$gui_deb" "$cli_msi" "$gui_msi"; do
    rm -- "$fixture/dist/$missing"
    if run_report; then
        echo "Artifact policy accepted missing $missing" >&2
        exit 1
    fi
    touch "$fixture/dist/$missing"
done
run_report || { cat "$fixture/result.log"; exit 1; }
echo 'PASS: both DEB packages and both MSI installers are independently required'

# Run the actual release case arm with a failing local packager. A verification
# rejection must remain visible in logs without failing the other formats.
appimage_case=$(sed -n '/^      linux-appimage)/,/^      linux-snap)/p' \
    "$root/scripts/package/release.sh" | sed '$d')
[[ -n "$appimage_case" ]] || { echo 'No AppImage release policy found' >&2; exit 1; }
printf '#!/bin/sh\necho "fixture: local AppImage verification rejected" >&2\nexit 1\n' \
    > "$fixture/scripts/package/appimage.sh"
(
    root_dir="$fixture"
    dist_dir="$fixture/dist"
    os_tag=linux
    tag=linux-appimage
    eval "case \"\$tag\" in $appimage_case esac"
) > "$fixture/appimage-result.log" 2>&1 || {
    cat "$fixture/appimage-result.log"
    exit 1
}
grep -q 'warn: optional AppImage skipped' "$fixture/appimage-result.log"
grep -q 'fixture: local AppImage verification rejected' "$fixture/dist/appimage-pack.log"
echo 'PASS: optional AppImage failure warns and preserves its diagnostic log'
