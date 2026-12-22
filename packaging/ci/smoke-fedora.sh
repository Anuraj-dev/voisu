#!/usr/bin/env bash
set -euo pipefail

# Fedora latest install-smoke for the release gate (ticket 14).
#
# Builds the binary RPM with the existing tooling (packaging/build-rpm.sh) from
# the tag checkout, installs it via dnf, and asserts the binaries run and both
# shipped user units verify. Publishing is gated on this job, so it exercises
# the real Fedora package path end-to-end before the COPR channel rebuilds.
#
# PACKAGE ONLY, NO TESTS: this job proves the RPM builds and installs, not the
# test suite (ci.yml gates that on every PR, and COPR runs the spec's %check).
# VOISU_RPM_SKIP_PRECHECK=1 skips build-rpm.sh's cargo test/build/check, and
# VOISU_RPM_FAST=1 passes rpmbuild --nocheck and drops the debuginfo/debugsource
# subpackages, and swaps Fedora's slow compile flags for quick ones. The same main
# + Overlay package is installed, but its binaries are less optimized than COPR's;
# this RPM is never published. The build
# still runs as a non-root `builder` with TMPDIR=/var/tmp (a size-capped /tmp
# tmpfs would overflow); see packaging/RELEASING.md.
#
# DEGRADED IN A CONTAINER: there is no systemd user session, so the full
# `voisu service install`/enable flow in packaging/fedora-smoke.sh cannot run
# here (that is the ticket 15 live-desktop smoke). Unit files are checked
# statically with `systemd-analyze verify`, which needs no session; the packaged
# metadata (Requires/file list) is asserted directly.

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd "$script_dir/../.." && pwd)

echo "== provision Fedora build + test toolchain =="
# Keep in step with voisu.spec BuildRequires; the last line builds the
# whisper.cpp worker (Vulkan) for Local transcription.
dnf -y install \
    rust cargo gcc make pkgconf-pkg-config \
    rpm-build systemd-rpm-macros systemd git \
    dbus-daemon python3 curl \
    gtk4-devel gtk4-layer-shell-devel libxkbcommon-devel \
    cmake gcc-c++ vulkan-loader-devel glslc spirv-headers-devel

# makepkg-style hygiene: build the RPM as a non-root user.
useradd -m builder 2>/dev/null || true
chown -R builder:builder "$repo_root"

echo "== build the RPM via packaging/build-rpm.sh (non-root, no tests, no debuginfo) =="
su builder -c "
    set -euo pipefail
    cd '$repo_root'
    git config --global --add safe.directory '$repo_root'
    export TMPDIR=/var/tmp VOISU_RPM_OUTPUT_DIR='$repo_root/dist/rpm'
    export VOISU_RPM_SKIP_PRECHECK=1 VOISU_RPM_FAST=1
    packaging/build-rpm.sh
"

# Install the main package + the Overlay subpackage (skip any debuginfo/debugsource).
echo "== dnf install the built RPMs =="
mapfile -t rpms < <(ls "$repo_root"/dist/rpm/voisu-*.x86_64.rpm | grep -vE 'debug(info|source)')
test "${#rpms[@]}" -ge 1
dnf -y install "${rpms[@]}"

echo "== binaries =="
rpm -q voisu
test -x /usr/bin/voisu
test -x /usr/bin/voisu-daemon
test -x /usr/bin/voisu-overlay
voisu --version
voisu-daemon --help >/dev/null

echo "== systemd-analyze verify (both user units) =="
systemd-analyze verify /usr/lib/systemd/user/voisu.service
systemd-analyze verify /usr/lib/systemd/user/voisu-overlay.service

echo "== fresh-home safety: the unit provisions its own config/state dirs =="
# A fresh home that never created ~/.config/voisu or ~/.local/state/voisu must
# still start. ProtectSystem=strict + ReadWritePaths=%h/.config/voisu failed
# systemd's namespace setup (status=226/NAMESPACE) on such a host, restart-looping
# into start-limit-hit. The unit now declares ConfigurationDirectory/StateDirectory
# (systemd creates them BEFORE sandbox setup); ReadWritePaths must reference no %h
# home path. No systemd user session exists in this container, so this static check
# is the strongest honest guard here; the live-desktop start smoke covers runtime.
unit=/usr/lib/systemd/user/voisu.service
grep -qx 'ConfigurationDirectory=voisu' "$unit"
grep -qx 'StateDirectory=voisu' "$unit"
if grep -Eq '^ReadWritePaths=.*%h' "$unit"; then
    echo "FAIL: voisu.service ReadWritePaths still references a %h home path"; exit 1
fi
grep -qx 'Environment=VOISU_ENABLE_DPR=1' "$unit"
grep -qx 'After=graphical-session.target wayland-session-waitenv.service dbus.socket pipewire.service' "$unit"
grep -qx 'Wants=dbus.socket pipewire.service' "$unit"
grep -qx 'PartOf=graphical-session.target' "$unit"
# No start condition on the daemon unit: a condition skip is never retried. The
# daemon waits for the display environment itself; exit 78 means it gave up.
if grep -q '^ConditionEnvironment=' "$unit"; then
    echo "FAIL: packaged voisu.service must not gate startup on ConditionEnvironment"; exit 1
fi
grep -qx 'RestartPreventExitStatus=78' "$unit"
grep -qx 'WantedBy=graphical-session.target' "$unit"
if grep -Eq '^(After|Wants)=.*xdg-desktop-portal\.service' "$unit"; then
    echo "FAIL: packaged voisu.service must not own xdg-desktop-portal.service"; exit 1
fi
overlay_unit=/usr/lib/systemd/user/voisu-overlay.service
grep -qx 'After=graphical-session.target wayland-session-waitenv.service voisu.service' "$overlay_unit"
grep -qx 'PartOf=graphical-session.target' "$overlay_unit"
grep -qx 'ConditionEnvironment=WAYLAND_DISPLAY' "$overlay_unit"
grep -qx 'WantedBy=graphical-session.target' "$overlay_unit"
if grep -Eq '^(After|Wants)=.*xdg-desktop-portal\.service' "$overlay_unit"; then
    echo "FAIL: packaged voisu-overlay.service must not own xdg-desktop-portal.service"; exit 1
fi
if grep -Eq '^Environment=.*VOISU_ENABLE_QWEN_FORMAT' "$unit"; then
    echo "FAIL: packaged voisu.service must not set VOISU_ENABLE_QWEN_FORMAT"; exit 1
fi
echo "[evidence] voisu.service declares Configuration/StateDirectory and no %h ReadWritePaths"

# Packaged-metadata assertions (crib of packaging/fedora-smoke.sh's checks that
# do not need a user session).
echo "== packaged metadata =="
rpm_files=$(rpm -ql voisu)
grep -qx '/usr/bin/voisu' <<<"$rpm_files"
grep -qx '/usr/bin/voisu-daemon' <<<"$rpm_files"
grep -qx '/usr/lib/systemd/user/voisu.service' <<<"$rpm_files"
rpm_requires=$(rpm -q --requires voisu)
grep -qx 'wl-clipboard' <<<"$rpm_requires"
grep -qx 'wireplumber' <<<"$rpm_requires"
grep -qx 'curl' <<<"$rpm_requires"
grep -qx '/usr/bin/secret-tool' <<<"$rpm_requires"

echo "PASS: fedora:latest install-smoke (RPM build+install + binaries + unit verify + metadata)"
