Name:           voisu
Version:        1.10.0
%{!?voisu_commit:%global voisu_commit unknown}
# Release is computed by the build scripts and baked in as %%global voisu_release
# (see packaging/rpm-lib.sh for the unified policy). ONE spec, all channels:
#   - pre-release builds (build-rpm.sh dev path AND COPR snapshots via
#     build-srpm.sh / make-srpm.sh): 0.<count>.<ct>.git<sha> — the leading 0.
#     keeps every snapshot below any tagged release, and the commit-count primary
#     key increases for any descendant commit (immune to committer clock skew).
#   - tagged releases: a plain integer N from the committed packaging/rpm-release.
# The fallback below is only reached if the spec is built raw without the scripts;
# its leading 0. keeps such an accidental build below every real release.
Release:        %{?voisu_release}%{!?voisu_release:0.0.gitunknown}%{?dist}
Summary:        Voice dictation for Linux desktops (Cloud or Local)
# Voisu is MIT; the statically linked ring crate adds ISC (new code),
# Apache-2.0 and BSD-3-Clause (BoringSSL-derived code), plus MIT/Apache-2.0
# (once_cell polyfill) and Apache-2.0 (fiat). Ring's full upstream license tree
# ships in %%license under ring/.
License:        MIT AND Apache-2.0 AND ISC AND BSD-3-Clause
URL:            https://github.com/Anuraj-Dev/voisu
Source0:        %{name}-%{version}.tar.gz
Source1:        voisu-vendor-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  systemd-rpm-macros
BuildRequires:  dbus-daemon
BuildRequires:  python3
BuildRequires:  curl
# Fedora test subprocess ownership: dbus-daemon provides dbus-daemon,
# python3 provides /usr/bin/python3, and curl provides /usr/bin/curl.
# https://packages.fedoraproject.org/pkgs/dbus/dbus-daemon/
# https://packages.fedoraproject.org/pkgs/python3.14/python3/
# https://packages.fedoraproject.org/pkgs/curl/curl/
BuildRequires:  pkgconfig(gtk4)
BuildRequires:  pkgconfig(gtk4-layer-shell-0)
BuildRequires:  pkgconfig(xkbcommon)
# The whisper.cpp worker (crates/voisu-whisper-sys): cmake and a C++ compiler
# build the vendored tree, and ggml's Vulkan backend compiles its shaders with
# glslc against the Vulkan and SPIR-V headers.
BuildRequires:  cmake
BuildRequires:  gcc-c++
BuildRequires:  vulkan-loader-devel
BuildRequires:  glslc
BuildRequires:  spirv-headers-devel

# voisu-local-asr bundles a pinned whisper.cpp release (vendored by
# crates/voisu-whisper-sys/vendor.sh) and the ggml inside it (MIT, see
# THIRD_PARTY_NOTICES.md). libggml-vulkan.so links libvulkan.so.1, which rpm
# turns into the vulkan-loader requirement; without a Vulkan driver the worker
# reports the GPU missing and never falls back to the CPU on its own.
Provides:       bundled(whisper-cpp) = 1.9.5
Provides:       bundled(ggml) = 0.26.0
# Those libraries are private to %%{_libexecdir}/voisu: never offer them as
# system sonames, and never ask the system for them.
%global __provides_exclude_from ^%{_libexecdir}/voisu/.*$
%global __requires_exclude ^lib(whisper|ggml)[-a-z0-9_]*\\.so.*$

# These are actual external boundaries in system.rs: wl-copy/wl-paste, pw-record,
# wpctl, curl, and secret-tool. Fedora ownership was verified against the
# package file lists: pipewire-utils ships pw-record
# (https://packages.fedoraproject.org/pkgs/pipewire/pipewire-utils/fedora-43-updates.html),
# wireplumber ships wpctl
# (https://packages.fedoraproject.org/pkgs/wireplumber/wireplumber/fedora-43-updates.html),
# and libsecret ships secret-tool
# (https://packages.fedoraproject.org/pkgs/libsecret/libsecret/fedora-43-updates.html).
# secret-tool is required as a FILE dependency: Voisu needs the binary, not the
# library, and `Requires: libsecret` trips rpmlint's explicit-lib-dependency.
# libei is dlopen()'d by SONAME and is therefore an optional runtime capability
# rather than a hard build/link dependency.
Requires:       wl-clipboard
Requires:       pipewire-utils
Requires:       wireplumber
Requires:       curl
Requires:       /usr/bin/secret-tool
Recommends:     libei%{?_isa}
# Only `voisu file` runs ffmpeg.
Suggests:       /usr/bin/ffmpeg
%{?systemd_requires}

%description
Voisu is voice dictation for Linux desktops, with Fedora KDE Plasma on Wayland
as the primary target. Press the Trigger Key, speak, and the Transcript is
delivered into the focused application. It transcribes with Cloud providers
(Deepgram and Groq) or an optional Local model. The daemon and CLI stay usable
without GTK and use desktop portals for the Trigger Key and direct Delivery,
with clipboard preservation as the fallback.

The package is built from a Cargo.lock-pinned source archive of one exact git
commit. Pre-release builds carry that commit in their Release string; tagged
releases carry it as the %%global voisu_commit baked into the SRPM's spec.

%package overlay
Summary:        Optional GTK4 Voisu Overlay
Requires:       %{name}%{?_isa} = %{version}-%{release}
Requires:       gtk4%{?_isa}
Requires:       gtk4-layer-shell%{?_isa}
%{?systemd_requires}

%description overlay
Optional observer-only GTK4 Overlay feedback for Voisu. The base package is
GTK-free; installing this package adds the separate Overlay process.

%prep
%autosetup -n %{name}-%{version}
tar -xzf %{SOURCE1} -C ..
# Statically linked ring carries ISC, Apache-2.0, BSD-3-Clause and MIT texts; its
# full upstream license tree must ship with the RPM. Preserve ring's UPSTREAM
# names/paths (ring/... with the once_cell polyfill and fiat sub-paths) so the
# cross-references inside ring's own LICENSE manifest resolve. Source of truth is
# the vendored ring crate inside the Source1 vendor tarball.
_ringsrc=../voisu-vendor-%{version}/ring
mkdir -p ring/src/polyfill/once_cell ring/third_party/fiat
cp $_ringsrc/LICENSE                                ring/LICENSE
cp $_ringsrc/LICENSE-BoringSSL                       ring/LICENSE-BoringSSL
cp $_ringsrc/LICENSE-other-bits                      ring/LICENSE-other-bits
cp $_ringsrc/src/polyfill/once_cell/LICENSE-APACHE   ring/src/polyfill/once_cell/LICENSE-APACHE
cp $_ringsrc/src/polyfill/once_cell/LICENSE-MIT      ring/src/polyfill/once_cell/LICENSE-MIT
cp $_ringsrc/third_party/fiat/LICENSE                ring/third_party/fiat/LICENSE
mkdir -p .cargo
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "../voisu-vendor-%{version}"
EOF

%build
cargo build --offline --release --locked --workspace
cargo build --offline --release --locked -p voisu-app --features overlay --bin voisu-overlay
# The worker gets its own target dir: its Vulkan build of voisu-whisper-sys
# would otherwise trade places with the CPU-only libraries the workspace build
# and %%check copy into target/release.
cargo build --offline --release --locked -p voisu-local-asr --features vulkan --target-dir target/worker

%check
# Constrained builders (mock/COPR) do not inherit the caller's environment, so
# export the tmpfs-quota workaround here: /var/tmp is real disk (default /tmp may
# be a size-capped tmpfs) and RUST_TEST_THREADS bounds the test processes that
# each spawn a dbus-daemon/python/curl subprocess. Documented repo gotcha.
export TMPDIR=/var/tmp
export RUST_TEST_THREADS=4
cargo test --offline --release --locked --workspace
cargo check --offline --release --locked -p voisu-app --features overlay

%install
install -D -m 0755 target/release/voisu %{buildroot}%{_bindir}/voisu
install -D -m 0755 target/release/voisu-daemon %{buildroot}%{_bindir}/voisu-daemon
install -D -m 0755 target/release/voisu-overlay %{buildroot}%{_bindir}/voisu-overlay
# The worker and the runtime files voisu-whisper-sys lists (libwhisper, libggml,
# libggml-base and every backend module) share one private directory; the
# worker finds them through its $ORIGIN rpath and loads the backends from it.
install -D -m 0755 target/worker/release/voisu-local-asr %{buildroot}%{_libexecdir}/voisu/voisu-local-asr
while read -r lib; do
    install -m 0755 "target/worker/release/$lib" %{buildroot}%{_libexecdir}/voisu/
done < target/worker/release/voisu-whisper-runtime.txt
# The daemon starts only a worker whose runtime list sits beside it.
install -m 0644 target/worker/release/voisu-whisper-runtime.txt %{buildroot}%{_libexecdir}/voisu/
packaging/ci/check-worker-runtime.sh %{buildroot}%{_libexecdir}/voisu
install -D -m 0644 packaging/voisu.service %{buildroot}%{_userunitdir}/voisu.service
install -D -m 0644 packaging/voisu-overlay.service %{buildroot}%{_userunitdir}/voisu-overlay.service
# Desktop entry makes a resolvable app_id (voisu) available to portal
# backends that support it; the stable session token is the primary fix.
install -D -m 0644 packaging/voisu.desktop %{buildroot}%{_datadir}/applications/voisu.desktop
install -D -m 0644 packaging/icons/voisu.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/voisu.svg

%post
%systemd_user_post voisu.service

%preun
%systemd_user_preun voisu.service

%postun
%systemd_user_postun voisu.service

%post overlay
%systemd_user_post voisu-overlay.service

%preun overlay
%systemd_user_preun voisu-overlay.service

%postun overlay
%systemd_user_postun voisu-overlay.service

%files
# %%license copies each listed FILE into %%{_licensedir}/%%{name}/ by BASENAME,
# which would flatten ring's tree and collide the three files named LICENSE
# (voisu's own MIT, ring/LICENSE, ring/third_party/fiat/LICENSE). Mark the whole
# ring DIRECTORY instead: rpm installs it recursively, preserving the upstream
# paths so ring's LICENSE-manifest cross-references resolve.
%license LICENSE
%license THIRD_PARTY_NOTICES.md
%license ring
%doc README.md
%{_bindir}/voisu
%{_bindir}/voisu-daemon
%dir %{_libexecdir}/voisu
%{_libexecdir}/voisu/voisu-local-asr
%{_libexecdir}/voisu/voisu-whisper-runtime.txt
%{_libexecdir}/voisu/lib*.so*
%{_userunitdir}/voisu.service
%{_datadir}/applications/voisu.desktop
%{_datadir}/icons/hicolor/scalable/apps/voisu.svg

%files overlay
%{_bindir}/voisu-overlay
%{_userunitdir}/voisu-overlay.service

%changelog
* Fri Jan 01 2027 Voisu maintainers <voisu@example.invalid> - 1.10.0-1
- feat(cli): transcribe an existing audio or video file (#393)

* Wed Dec 30 2026 Voisu maintainers <voisu@example.invalid> - 1.9.1-1
- fix(cloud): return to Groq and Deepgram before Nari Labs shuts down (#391)

* Wed Dec 30 2026 Voisu maintainers <voisu@example.invalid> - 1.9.0-1
- feat(cloud): run Cloud on Nari Labs and Deepgram, and remove Instant (#387)
- test: remove tests that only check themselves (#385)
- ci: cut repeated CI work, check the desktop app and block releases when CI fails (#381)
- test(app): wait for the fake recorder instead of 50 ms (#384)

* Tue Dec 22 2026 Voisu maintainers <voisu@example.invalid> - 1.8.2-1
- fix(core): stop dictation from inventing names you never said (#369)
- test: catch broken repo rules in CI instead of by eye (#383)

* Mon Dec 21 2026 Voisu maintainers <voisu@example.invalid> - 1.8.1-1
- fix(overlay): keep the live bars in the last minute instead of text (#380)

* Thu Dec 10 2026 Voisu maintainers <voisu@example.invalid> - 1.8.0-1
- fix(overlay): keep user gtk.css from painting a box behind the pill (#378)
- feat(delivery): paste with Ctrl+V / Ctrl+Shift+V on Hyprland without a paste bind (#377)
- fix(setup): install the Hyprland Trigger Key on any Lua config, not just Omarchy (#376)

* Wed Dec 09 2026 Voisu maintainers <voisu@example.invalid> - 1.7.0-1
- feat(tui): offer the Instant cloud model in setup and the TUI (#372)
- feat(desktop): add the Instant cloud model (Nari Labs) to the Windows app (#373)

* Wed Dec 09 2026 Voisu maintainers <voisu@example.invalid> - 1.6.0-1
- feat(asr): add the Instant cloud model, powered by Nari Labs (#371)
- chore(deps): update serde, serde_json and pin-project-lite past new advisories (#374)

* Thu Dec 03 2026 Voisu maintainers <voisu@example.invalid> - 1.5.5-1
- fix(windows): keep the microphone working after Windows switches the default mic (#365)

* Wed Dec 02 2026 Voisu maintainers <voisu@example.invalid> - 1.5.4-1
- fix(linux): keep pasting after a Hyprland config reload (#368)
- docs: correct stale and inaccurate claims across user docs (#367)

* Fri Nov 27 2026 Voisu maintainers <voisu@example.invalid> - 1.5.3-1
- fix(linux): restore paste on Omarchy 4.6 and Hyprland 0.57 (#366)

* Tue Nov 24 2026 Voisu maintainers <voisu@example.invalid> - 1.5.2-1
- fix(windows): probe the Trigger Key hook before reinstalling it (#363)

* Tue Nov 24 2026 Voisu maintainers <voisu@example.invalid> - 1.5.1-1
- fix(deps): update url to 2.5.9 for RUSTSEC-2026-0592 (#364)
- docs(readme): name Omarchy support and fix stale Local claims (#361)

* Sat Nov 21 2026 Voisu maintainers <voisu@example.invalid> - 1.5.0-1
- Maintenance release.

* Sat Nov 21 2026 Voisu maintainers <voisu@example.invalid> - 1.4.0-1
- feat(windows): keep the microphone ready so the first word isn't cut off (#360)

* Sat Nov 21 2026 Voisu maintainers <voisu@example.invalid> - 1.3.0-1
- feat(windows): add opt-in Local mode with on-device transcription (#359)

* Fri Nov 20 2026 Voisu maintainers <voisu@example.invalid> - 1.2.0-1
- feat(windows): keep the dictation on the clipboard like Linux (#357)

* Fri Nov 20 2026 Voisu maintainers <voisu@example.invalid> - 1.1.0-1
- feat(tui): group settings into clear sections (#358)
- ci(test): run the Test gate on cargo-nextest and fix the overlay move flake (#356)

* Fri Nov 20 2026 Voisu maintainers <voisu@example.invalid> - 1.0.1-1
- fix(windows): show the tick as soon as the app takes the text (#355)
- ci(release): start source-build install-smokes right after validate (#354)

* Fri Nov 20 2026 Voisu maintainers <voisu@example.invalid> - 1.0.0-1
- docs: cover every Voisu 1.0.0 feature in the README and guides (#349)

* Fri Nov 20 2026 Voisu maintainers <voisu@example.invalid> - 0.93.1-1
- fix(windows): faster microphone start that honours Stop and Esc (#348)

* Fri Nov 20 2026 Voisu maintainers <voisu@example.invalid> - 0.93.0-1
- feat(windows): same pill on Windows and macOS with Move and Reset (#347)
- feat(overlay): movable 120x40 pill on the focused monitor (#346)

* Fri Nov 20 2026 Voisu maintainers <voisu@example.invalid> - 0.92.1-1
- fix(ci): accept heapless 0.8 advisories that flacenc cannot reach (#351)

* Thu Nov 19 2026 Voisu maintainers <voisu@example.invalid> - 0.92.0-1
- feat(local): keep the Local model loaded by default (#345)

* Thu Nov 19 2026 Voisu maintainers <voisu@example.invalid> - 0.91.1-1
- fix(local): drop the dialogue dash small.en puts before some transcripts (#344)

* Thu Nov 19 2026 Voisu maintainers <voisu@example.invalid> - 0.91.0-1
- feat(local): add a Fast Local model for hosts without a GPU (#343)

* Wed Nov 18 2026 Voisu maintainers <voisu@example.invalid> - 0.90.1-1
- fix(local): trim the Local install consent to the download size (#342)

* Wed Nov 18 2026 Voisu maintainers <voisu@example.invalid> - 0.90.0-1
- feat(local): make setup install the whisper.cpp Local model (#341)

* Wed Nov 18 2026 Voisu maintainers <voisu@example.invalid> - 0.89.0-1
- feat(local): install the whisper.cpp Local model with resumable downloads and GPU choice (#340)

* Wed Nov 18 2026 Voisu maintainers <voisu@example.invalid> - 0.88.0-1
- feat(local-asr): add a native whisper.cpp Local worker behind local-dev (#339)

* Tue Nov 17 2026 Voisu maintainers <voisu@example.invalid> - 0.87.0-1
- feat(local): give Local mode spoken new lines, punctuation and built-in boost words (#338)

* Tue Nov 17 2026 Voisu maintainers <voisu@example.invalid> - 0.86.0-1
- feat(local): stop Local mode typing words on silent Recordings (#337)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.85.0-1
- feat(local): free Local model memory after five idle minutes (#336)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.84.1-1
- fix(local): keep the Dictionary prompt when one term has a tab (#335)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.84.0-1
- feat(local): spell Dictionary words better in Local distil transcripts (#334)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.83.1-1
- fix(local): unload an unavailable Local worker when Cloud is selected (#333)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.83.0-1
- feat(local): correct misheard Dictionary names by sound (#332)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.82.1-1
- fix(core): stop silent DC-offset recordings from reaching the model (#329)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.82.0-1
- fix(local): keep Local working after upgrades change worker files (#331)
- feat(tools): bench local ASR models against a locked corpus (#330)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.81.2-1
- fix(local): free Local GPU memory when Cloud is selected (#328)

* Sun Nov 15 2026 Voisu maintainers <voisu@example.invalid> - 0.81.1-1
- fix(core): stop pasting a repeated "Thank you" from a silent tap (#327)

* Sat Nov 14 2026 Voisu maintainers <voisu@example.invalid> - 0.81.0-1
- feat(star): ask Linux users for a GitHub star after steady use (#326)

* Sat Nov 14 2026 Voisu maintainers <voisu@example.invalid> - 0.80.0-1
- feat(tools): benchmark cloud speech-to-text and reconstruction models (#325)

* Fri Nov 13 2026 Voisu maintainers <voisu@example.invalid> - 0.79.0-1
- feat(desktop): open as a compact portrait window that can resize and go full screen (#324)

* Fri Nov 13 2026 Voisu maintainers <voisu@example.invalid> - 0.78.1-1
- fix(desktop): go back to the three-bar logo (#323)
- docs(readme): lead with the product and move platform guides into docs (#322)

* Fri Nov 13 2026 Voisu maintainers <voisu@example.invalid> - 0.78.0-1
- feat(desktop): split settings into pages and show what's new after an update (#320)
- test(cli): expect the update-check line in voisu --help (#321)

* Wed Nov 11 2026 Voisu maintainers <voisu@example.invalid> - 0.77.0-1
- feat(windows): ask for a GitHub star after steady use, with a permanent Settings card (#319)

* Wed Nov 11 2026 Voisu maintainers <voisu@example.invalid> - 0.76.0-1
- feat(update): check for updates once a day from the daemon and show it on Home (#318)
- ci(release): skip tests and debuginfo in the Fedora install-smoke (#316)

* Wed Nov 11 2026 Voisu maintainers <voisu@example.invalid> - 0.75.1-1
- fix(deps): bump rustix to 1.1.6 for RUSTSEC-2026-0486 (#317)
- docs(readme): add macOS install and platform details (#315)

* Wed Nov 11 2026 Voisu maintainers <voisu@example.invalid> - 0.75.0-1
- feat(macos): run Voisu on Apple Silicon Macs (#310)
- docs(readme): remove em dashes and reformat for scanning (#313)

* Sun Nov 08 2026 Voisu maintainers <voisu@example.invalid> - 0.74.2-1
- fix(core): stop Intent Reconstruction from dropping dictated speech (#312)

* Sun Nov 08 2026 Voisu maintainers <voisu@example.invalid> - 0.74.1-1
- fix(core): stop pasting "Thank you" on silent recordings (#311)

* Fri Nov 06 2026 Voisu maintainers <voisu@example.invalid> - 0.74.0-1
- feat(windows): split the settings window into setup, overview and settings (#309)

* Fri Nov 06 2026 Voisu maintainers <voisu@example.invalid> - 0.73.1-1
- fix(tone): keep sentence-start capitals and I in informal text (#308)

* Thu Nov 05 2026 Voisu maintainers <voisu@example.invalid> - 0.73.0-1
- feat(tone): write informal text in lowercase with more abbreviations (#307)

* Thu Nov 05 2026 Voisu maintainers <voisu@example.invalid> - 0.72.0-1
- feat(tui): add a Tone row to Settings and Home (#306)

* Thu Nov 05 2026 Voisu maintainers <voisu@example.invalid> - 0.71.0-1
- feat(tone): add informal tone with chat abbreviations (#305)

* Thu Nov 05 2026 Voisu maintainers <voisu@example.invalid> - 0.70.1-1
- fix(delivery): read Omarchy's paste chords from its binding (#304)
- chore(dev): switch the real Voisu to a dev build and bench local models (#303)
- chore(dev): run the CI gates locally and check PR titles (#302)

* Thu Nov 05 2026 Voisu maintainers <voisu@example.invalid> - 0.70.0-1
- Set up and check Voisu from one terminal interface (#301)

* Tue Nov 03 2026 Voisu maintainers <voisu@example.invalid> - 0.69.2-1
- fix(overlay): show the check mark the moment the paste lands (#300)

* Tue Nov 03 2026 Voisu maintainers <voisu@example.invalid> - 0.69.1-1
- fix(windows): offer only the preset Trigger Keys (#299)

* Tue Nov 03 2026 Voisu maintainers <voisu@example.invalid> - 0.69.0-1
- feat(cli): update Voisu on Linux without compiling it (#298)
- fix(capture): make the Linux overlay meter move live like Windows (#297)
- Describe Voisu as Linux and Windows dictation (#296)

* Tue Nov 03 2026 Voisu maintainers <voisu@example.invalid> - 0.68.0-1
- feat(windows): let users choose their own Trigger Key (#295)

* Tue Nov 03 2026 Voisu maintainers <voisu@example.invalid> - 0.67.0-1
- feat(formatting): turn local formatting on by default on Linux and Windows (#294)

* Tue Nov 03 2026 Voisu maintainers <voisu@example.invalid> - 0.66.0-1
- feat(packaging): ship the Voisu logo as the Linux app icon (#292)
- Linux overlay: level bars glide like the Windows waveform (#290)
- Windows: settings for auto-paste, overlay size and boost words, plus a Delivered check mark (#289)
- Windows W5: release the installer and update from GitHub (#287)
- Windows W3: paste transcripts into the focused app and restore the clipboard (#286)
- Windows W2: dictate with Ctrl+Win through the cloud pipeline (#285)
- Windows W4: recording overlay capsule with live level bars (#284)
- Windows W1: installable tray shell that saves provider keys (#283)
- docs(adr): record cloud-only Tauri shell for Windows (#281)
- Make the cloud pipeline portable so Voisu can build for Windows (#280)
- Clear the cargo-audit advisories blocking CI (#282)

* Tue Oct 13 2026 Voisu maintainers <voisu@example.invalid> - 0.65.0-1
- feat(local): install Parakeet CPU as a Consented Install (#279)

* Mon Oct 12 2026 Voisu maintainers <voisu@example.invalid> - 0.64.0-1
- feat(local): make Local launch-ready with honest readiness, no filler text, and a compact setup (#27

* Mon Sep 28 2026 Voisu maintainers <voisu@example.invalid> - 0.63.1-1
- fix(ubuntu): start the daemon once GNOME exports the display (#277)

* Mon Sep 21 2026 Voisu maintainers <voisu@example.invalid> - 0.63.0-1
- feat(ubuntu): support GNOME setup and native overlay

* Sat Sep 19 2026 Voisu maintainers <voisu@example.invalid> - 0.62.2-1
- fix(ir): point Groq reconciliation at qwen/qwen3.8-27b (#275)

* Fri Sep 11 2026 Voisu maintainers <voisu@example.invalid> - 0.62.1-1
- test(delivery): pin clipboard recovery failure and budget semantics
- fix(delivery): recover a stale Wayland selection once, then retry

* Fri Sep 11 2026 Voisu maintainers <voisu@example.invalid> - 0.62.0-1
- fix(worker): correct cgroup join ordering, close x32 and Landlock gaps
- fix(worker): fail the sandbox gate closed when delegation is absent
- feat(worker): enforce Local sandbox and resource cgroup (#266)

* Fri Sep 11 2026 Voisu maintainers <voisu@example.invalid> - 0.61.0-1
- test(worker): assert read_capped contract instead of exact kept length
- feat(local-worker): truthful persistent Local worker (#265)

* Fri Sep 11 2026 Voisu maintainers <voisu@example.invalid> - 0.60.1-1
- docs(bakeoff): attest frozen corpus metadata
- fix(bakeoff): require complete privacy-safe reports
- docs(bakeoff): document runtime/model/tool lock and public-report check
- fix(bakeoff): freeze runtime/model hashes, scoring-tool lock, public-report gate
- fix(bakeoff): enforce real speech and scoring contract

* Thu Sep 10 2026 Voisu maintainers <voisu@example.invalid> - 0.60.0-1
- refactor(local): remove unused unavailable worker
- fix(local): gate production Local behind evidence, rename Pilot Candidate
- test(local): assert setup download safety message
- fix(local): unblock pilot install and host-proof the suite
- feat(local): Arch pilot offline path on whisper-cli base.en

* Wed Sep 09 2026 Voisu maintainers <voisu@example.invalid> - 0.59.0-1
- feat(packaging): add Local ASR profile and rollback contracts (#260)

* Wed Sep 09 2026 Voisu maintainers <voisu@example.invalid> - 0.58.0-1
- feat(local): present truthful Local status, doctor, Setup, and Overlay (#259)

* Wed Sep 09 2026 Voisu maintainers <voisu@example.invalid> - 0.57.0-1
- feat(local): route Cloud vs Local before constructing dependencies (#258)

* Tue Sep 08 2026 Voisu maintainers <voisu@example.invalid> - 0.56.0-1
- feat(local): add catalog installer and supervised worker (#257)

* Tue Sep 08 2026 Voisu maintainers <voisu@example.invalid> - 0.55.0-1
- feat(config): add typed Local/Cloud ASR mode without enabling capture (#256)

* Tue Sep 08 2026 Voisu maintainers <voisu@example.invalid> - 0.54.0-1
- feat(local): add R3/R5 spike and locked English bakeoff harness (#255)
- test(diagnostics): prove stop-anchored timing excludes speech (#254)

* Tue Sep 08 2026 Voisu maintainers <voisu@example.invalid> - 0.53.0-1
- feat(config): enable Intent Reconstruction from writing smart

* Tue Sep 08 2026 Voisu maintainers <voisu@example.invalid> - 0.52.0-1
- feat(delivery): paste Hyprland transcripts through send_key_state

* Mon Sep 07 2026 Voisu maintainers <voisu@example.invalid> - 0.51.0-1
- feat(ir): join letter-by-letter spellings in Intent Reconstruction

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.50.0-1
- feat(config,replay): transcription language surface + machine-readable replay

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.49.0-1
- feat(reconcile): confidence-aware divergence arbitration + Groq word confidences

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.48.0-1
- feat(compose): per-span adjudication — valid spans apply, invalid spans drop

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.47.0-1
- fix(vocabulary): per-term occurrence counters; shared minima cache only
- fix(vocabulary): occurrence-indexed confidence gate; dotted terms fail closed
- feat(vocabulary): user vocabulary correction + Deepgram keyterm wiring

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.46.0-1
- docs(eval): dWER column renders raw fractions, not percentage points
- feat(eval): corpus scoring harness — adjudicate, score, compare, one number per change

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.45.0-1
- fix(grammar): bare email locals authorize only via the spoken at or whole utterance
- feat(grammar): spoken numbers, times, currency, email-speak in the local formatter

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.44.4-1
- test(transcript-quality): seeded reference-matrix equivalence battery for levenshtein_ops
- perf: measured quick wins — LazyLock regexes, buffer drain, rolling WER matrix

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.44.3-1
- fix(tests+overlay): inject portal endpoints in tests; bound Overlay status IPC

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.44.2-1
- fix(transcript-quality): apply machine-applicable collapsible_if fixes
- fix(review): tool MSRV 1.92; dedupe doc line; bump-workflow wording; runner comment
- ci(version-bump): keep tools/transcript-quality lockfile in sync
- ci: gates measure what ships — MSRV 1.92, overlay clippy, transcript-quality --locked, doc gate

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.44.1-1
- fix(security): close url-vs-curl parser differential; tighten binding checks
- fix(security): parse provider endpoints; fail closed on duplicate Trigger Key bindings

* Sat Sep 05 2026 Voisu maintainers <voisu@example.invalid> - 0.44.0-1
- feat(telemetry): truthful stop-anchored latency fields (schema 2)
- docs: truth pass on provider model, host status, and CLI reference

* Thu Sep 03 2026 Voisu maintainers <voisu@example.invalid> - 0.43.2-1
- test(app): wait out the reconstruction window before the settled history assert
- ci: cover tools/transcript-quality in the format gate
- style: apply rustfmt to tools/transcript-quality
- docs(host): resolve Left Alt vs Caps Lock contradiction
- test(app): deflake the timing-sensitive lifecycle harness
- refactor(app): split system.rs into subsystem modules
- ci: add rustfmt format gate
- style: apply rustfmt across the workspace
- docs(roadmap): record merged issue 205 repair
- docs(host): clarify current Arch development host
- docs(host): update Arch Hyprland status

* Thu Aug 27 2026 Voisu maintainers <voisu@example.invalid> - 0.43.1-1
- fix(release): test Caps Lock then Right Alt, not Left Alt
- fix(release): close host-shaped payload suffix collision
- fix(release): fail-close remaining Hyprland evidence gaps
- fix(release): fail-close packaged Hyprland evidence
- test(release): add Hyprland evidence gate

* Thu Aug 27 2026 Voisu maintainers <voisu@example.invalid> - 0.43.0-1
- fix(doctor): probe daemon clipboard usability instead of PATH
- fix(doctor): address readiness review findings
- fix(doctor): reuse one Status handshake
- feat(doctor): compare daemon session readiness

* Thu Aug 27 2026 Voisu maintainers <voisu@example.invalid> - 0.42.0-1
- fix(setup): read hyprctl binds past the 64KiB helper cap
- fix(setup): use yay for Arch Overlay recovery and restore bind planner
- fix(setup): skip computed Hyprland combination binds
- fix(setup): skip Omarchy bootstrap dofile and prompt Caps Lock
- fix(setup): force clipboard Delivery on Hyprland reruns
- fix(setup): close Hyprland review gaps
- fix(setup): use question-mark after Caps Lock reload
- fix(setup): apply Caps Lock kb_options without hypr.input require
- fix(setup): inspect sibling bindings.lua for Trigger occupancy
- feat(setup): prefer Caps Lock then Right Alt on Hyprland
- fix(setup): restart daemon after Hyprland settings
- feat(setup): orchestrate Hyprland configuration

* Wed Aug 26 2026 Voisu maintainers <voisu@example.invalid> - 0.41.0-1
- fix(paste): verify Hyprland Lua string paste binds as Simple
- fix(paste): verify opaque Hyprland Lua binds on the first invoke
- fix(paste): close remaining PR review gaps
- fix(delivery): harden verified Hyprland paste path
- feat(delivery): use verified Hyprland paste action

* Wed Aug 26 2026 Voisu maintainers <voisu@example.invalid> - 0.40.0-1
- fix(hyprland): treat Alt keysyms as occupied and reload on rerun
- fix(hyprland): scan paren-free imports and keep managed reruns
- fix(hyprland): fail closed on imported binding drift
- fix(hyprland): harden trigger binding rollback and parsing
- feat(setup): install conflict-safe Hyprland binding

* Tue Aug 25 2026 Voisu maintainers <voisu@example.invalid> - 0.39.0-1
- fix(service): remove graphical target ordering cycle
- fix(setup): harden Hyprland profile discovery
- fix(service): preserve X11 session startup
- feat(cli): simplify top-level help
- feat(setup): detect Hyprland setup profile
- fix(service): align units with graphical session

* Tue Aug 25 2026 Voisu maintainers <voisu@example.invalid> - 0.38.1-1
- fix(intent): accept Qwen reconstruction response shape (#217)

* Tue Aug 25 2026 Voisu maintainers <voisu@example.invalid> - 0.38.0-1
- feat(core): add host-only intent reconstruction (#216)

* Mon Aug 24 2026 Voisu maintainers <voisu@example.invalid> - 0.37.1-1
- fix(core): prefer complete safe source transcripts (#215)
- docs(research): add formatting model notes
- docs(status): record v0.35.2 host validation
- docs(research): record 2026-08-20 Grok 4.6 vs Sol review bakeoff (#214)

* Thu Aug 20 2026 Voisu maintainers <voisu@example.invalid> - 0.37.0-1
- feat(format): convert embedded first/second/third lists at boundaries (#213)
- feat(tools): mark and promote developer evidence (#212)

* Thu Aug 20 2026 Voisu maintainers <voisu@example.invalid> - 0.36.0-1
- feat(tools): add private full-pipeline transcript evaluator (#211)

* Thu Aug 20 2026 Voisu maintainers <voisu@example.invalid> - 0.35.2-1
- fix(core): keep section organization lossless (#210)
- docs(conventions): update stack run and test commands (#197)

* Thu Aug 13 2026 Voisu maintainers <voisu@example.invalid> - 0.35.1-1
- fix(packaging): only reject a Qwen Environment line (#196)

* Thu Aug 13 2026 Voisu maintainers <voisu@example.invalid> - 0.35.0-1
- feat(packaging): default-on local DPR organize, keep Qwen off (#195)
- test(dpr): add opt-in live Goal format path (#194)

* Thu Aug 13 2026 Voisu maintainers <voisu@example.invalid> - 0.34.0-1
- feat(dpr): admit formatting cloud only for leftover Goal (#193)

* Thu Aug 13 2026 Voisu maintainers <voisu@example.invalid> - 0.33.0-1
- test(format): update leftovers after stopping Goal heading
- feat(format): stop local Goal heading

* Thu Aug 13 2026 Voisu maintainers <voisu@example.invalid> - 0.32.0-1
- docs(review): record grok 4.6 vs sol medium first-pass on #191
- feat(format): convert first/second/third into numbered lines

* Thu Aug 13 2026 Voisu maintainers <voisu@example.invalid> - 0.31.0-1
- fix(format): keep ordinary dash nouns and converted spans
- fix(format): keep spoken marks through sections and later edits
- feat(format): convert spoken marks and quote/unquote

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.30.0-1
- fix(dpr): const-assert Qwen formatter default stays off
- test(dpr): lock independent Qwen and DPR flag matrix
- feat(dpr): keep Qwen formatter flag-off with host rollback docs
- test(dpr): add formatting regression and semantic corpus

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.29.0-1
- test(dpr): prove 5s accept window and validation clock
- feat(dpr): enforce a five-second formatting gate

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.28.0-1
- feat(dpr): send Qwen formatting requests as json_object
- fix(dpr): use contains for licensed heading lookup
- fix(dpr): count protected facts, curly quotes, and heading artifacts
- fix(dpr): keep protected facts through filler and backtrack labels
- feat(dpr): relax formatting lexical gates safely

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.27.0-1
- fix(dpr): drop redundant must_use on Result parser
- feat(dpr): replace derivation contract with small edits

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.26.3-1
- fix(dpr): validate transcript before formatting

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.26.2-1
- fix(dpr): clear trivial heads left after outro strip
- fix(dpr): classify outro hallucinations before source selection

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.26.1-1
- test(dpr): cover every forbidden cloud route
- fix(dpr): close ship gate review gaps
- test(dpr): lock hermetic ship gates

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.26.0-1
- fix(dpr): harden evaluation retention
- feat(dpr): add production diagnostics surface

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.25.0-1
- fix(dpr): satisfy clippy flag test
- feat(dpr): wire flagged rendering pipeline

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.24.0-1
- feat(dpr): add deadline-bounded cloud client

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.23.0-1
- fix(dpr): silence needless_range_loop in compose coverage
- fix(dpr): harden compose spans, seal, and exact-key parse (Sol R2 / #158)
- fix(dpr): seal compose baseline and harden gates (Sol R1 / #158)
- feat(dpr): #139 compose gate port (#158)

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.22.0-1
- feat(dpr): pure-local intent router (#157) (#168)

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.21.0-1
- feat(dpr): local baseline organizer + #138 corpus tests (#156) (#167)

* Wed Aug 12 2026 Voisu maintainers <voisu@example.invalid> - 0.20.0-1
- feat(dpr): domain types + rendering_policy CLI/config (#155) (#164)
- docs(research): Developer Prompt Rendering execution DAG (#145) (#154)
- docs(research): close #144 dual-ballot approval on DPR specification
- docs(research): Developer Prompt Rendering specification (#144) (#153)
- docs(research): #140 three-way model benchmark with Gemini live (#152)
- docs(research): Developer Prompt Rendering model benchmark (#140) (#151)
- docs(research): Developer Prompt Rendering diagnostics package (#142) (#150)

* Tue Aug 11 2026 Voisu maintainers <voisu@example.invalid> - 0.19.1-1
- fix(research): close #139 derivation completeness and source-order gates (#149)
- docs(research): structured combined-call contract prototype (#139)
- docs(research): Developer Prompt Rendering behavior corpus (#138)
- docs(research): prototype weighted intent routing package (#141)

* Mon Aug 10 2026 Voisu maintainers <voisu@example.invalid> - 0.19.0-1
- feat(app): integrate Smart Writing final transform gate

* Sun Aug 09 2026 Voisu maintainers <voisu@example.invalid> - 0.18.0-1
- feat(app): add Groq Minimal Grammar adapter (#131)

* Sun Aug 09 2026 Voisu maintainers <voisu@example.invalid> - 0.17.0-1
- feat(core): port Smart Writing grammar safety gate (#130)

* Sun Aug 09 2026 Voisu maintainers <voisu@example.invalid> - 0.16.0-1
- feat(core): SW3 local formatter + sealed FormattingBaseline (#115) (#129)

* Sun Aug 09 2026 Voisu maintainers <voisu@example.invalid> - 0.15.0-1
- feat(app): SW7 CredentialPreparationOwner + reaper credential lane (#120) (#127)

* Sun Aug 09 2026 Voisu maintainers <voisu@example.invalid> - 0.14.0-1
- feat(app): SW5 drop-safe async grammar HTTP client (#118) (#126)

* Sun Aug 09 2026 Voisu maintainers <voisu@example.invalid> - 0.13.0-1
- feat(diagnostics): SW8 Smart Writing diagnostic schema (#121) (#128)

* Sun Aug 09 2026 Voisu maintainers <voisu@example.invalid> - 0.12.0-1
- fix(core): list leading space + non-overlapping replace spans (#114)
- feat(core): add D_cmd-A formatting command parser (#114)

* Sun Aug 09 2026 Voisu maintainers <voisu@example.invalid> - 0.11.0-1
- feat(config): add Writing Mode CLI and persisted Smart/Literal (#113) (#116)
- docs(research): approve Smart Writing implementation specification (#103) (#112)
- docs(research): approve Smart Writing edit safety (#111)
- docs(research): define final-only transform pipeline (#110)
- docs(research): approve Smart Writing behavior corpus (#109)
- docs(research): add Smart Writing approval corpus (#108)

* Sat Aug 08 2026 Voisu maintainers <voisu@example.invalid> - 0.10.3-1
- fix(reconciliation): migrate default model to Qwen (#107)
- docs(research): record Groq reconciliation benchmark (#106)
- test(service): capture lifecycle flake evidence (#104)

* Sat Aug 08 2026 Voisu maintainers <voisu@example.invalid> - 0.10.2-1
- fix(deps): update event-listener for RUSTSEC-2026-0221 (#105)

* Tue Jul 28 2026 Voisu maintainers <voisu@example.invalid> - 0.10.1-1
- fix(overlay): drop poll_tick's latch guards before the warning arm commits

* Tue Jul 28 2026 Voisu maintainers <voisu@example.invalid> - 0.10.0-1
- refactor(overlay): group the per-tick inputs instead of growing arg lists
- fix(overlay): settle an accepted limit warning instead of leaving it open
- fix(daemon): race the controlled chunk delay against the Deadline clock
- fix(overlay): commit a limit warning only once the notifier accepts it
- fix(daemon): make the controlled capture enforce the clock it reports
- fix(overlay): route both notification paths through the truthful body
- fix(overlay): say what is true, and say only one thing per notifier tick
- fix(overlay): key the limit-warning latch to the Recording it warned about
- fix(daemon): report headroom against the capture's own Deadline clock
- test(daemon): prove status carries the Recording headroom over the wire
- feat(overlay): warn the user before the Recording limit cuts them off
- feat(daemon): report the remaining Recording headroom on the observer path
- feat(overlay): derive the approaching-limit warning stages from the ceiling
- test(overlay): pin the approaching-limit warnings to the derived ceiling

* Tue Jul 28 2026 Voisu maintainers <voisu@example.invalid> - 0.9.0-1
- style(daemon): satisfy int_plus_one on the legacy frame assertion
- style(diagnostics): pin the count bound at compile time
- test(diagnostics): decouple the retention test from selection policy
- fix(diagnostics): never present unknown history as durable truth
- fix(diagnostics): harden history durability and compatibility
- fix(journal): carry truncated_by through the rebase onto v0.7.0
- fix(diagnostics): never let a diagnostics precondition block startup
- perf(diagnostics): append records instead of rewriting the ring
- fix(diagnostics): retain history in the durable state directory
- fix(cli): reinstate the diagnostic response ceiling
- fix(journal): stop a diagnostic forging a structured record
- fix(ipc): negotiate diagnostic paging per request
- test(service): follow protocol socket version
- test(ipc): follow protocol version constant
- fix(diagnostics): close review gaps
- test(diagnostics): harden observability regressions
- fix(service): try-restart optional overlay
- fix(diagnostics): format startup failure timings
- fix(diagnostics): align server write deadline
- fix(diagnostics): separate journal timing records

* Tue Jul 28 2026 Voisu maintainers <voisu@example.invalid> - 0.8.0-1
- test(core): pin the outro narrowing and the wordless invariant through the contraction arm
- refactor(core): delete the lexical-difference override; the Groq default always wins
- fix(core): a wordless source transcript is never delivered while a sibling heard words
- test(core): RED - a wordless source transcript is delivered over heard words
- fix(core): narrow the outro anchor back to final-sentence-start or text-end
- fix(core): catch unpunctuated outros and stop refusing all-stopword dictations
- fix(core): asymmetric misheard spans must be vouched for by a dictionary term
- fix(core): anchor hallucinated outros to the final sentence and true up two guard comments
- fix(core): refuse all-stopword repairs, record delivered contractions, honor the longer-source rule 
- fix(core): decide lexically different near-identical pairs by a single misheard-span rule
- style(core): wrap the dictionary-term lookup chain
- test(core): pin that a misheard dictionary term cannot smuggle out an adjacent negation
- fix(core): anchor the meta-reasoning trigger and restore a floor repair cannot lose a dictation to
- feat(core): widen near-identical selection to lexically different Source Transcripts
- fix(core): scope the contraction floor to the merge and stop the merge arbitrating its own rejection
- test(core): prevent formatting-driven padding wins
- fix(core): cap sentence boundary credit
- fix(core): normalize linguistic contractions
- test(core): enforce formatting comparator fixtures
- fix(core): filter contraction fallback sources

* Mon Jul 27 2026 Voisu maintainers <voisu@example.invalid> - 0.7.0-1
- style(capture): keep the one-line notice assertions as rustfmt writes them
- refactor(daemon): rename publish_trigger_outcome to publish_terminal_outcome
- test(capture): name what the byte-cap floor actually pins
- feat(daemon): tell the operator when a Recording maximum override is clamped
- test(daemon): restore the recovery headroom the deepgram pause consumed
- test(capture): order the deadline-retention test instead of racing it
- fix(daemon): log self-terminated Recordings origin-neutrally
- feat(history): mark truncated Recordings and name the cap that fired
- fix(capture): clamp the Recording maximum and pin deadline retention
- fix(capture): retain partial reads at byte cap
- test(capture): keep fatal cleanup regressions
- test(capture): align recoverable deadline regressions
- test(daemon): pass outcome publication intent
- test(capture): inject production read failure
- test(capture): exercise production cap drain
- fix(delivery): warn on truncated clipboard fallback
- fix(daemon): publish self-termination outcome
- fix(capture): unify configured recording ceilings
- fix(capture): retain audio at recording deadline
- test(daemon): retain self-termination outcome

* Thu Jul 23 2026 Voisu maintainers <voisu@example.invalid> - 0.6.0-1
- fix(overlay): capsule fills the window, skip idle interpolation, lock 44-bar math
- feat(overlay): 44-bar meter with taller drawable

* Thu Jul 23 2026 Voisu maintainers <voisu@example.invalid> - 0.5.0-1
- fix(overlay): keep accessible description reachable when the label is hidden
- docs(overlay): update phase_glyph doc to graphics-first behavior
- fix(overlay): Processing has no glyph, graphics-only capsule fills full width, dedupe fallback no-sp
- test(overlay): satisfy clippy manual_range_contains in falloff assertion
- feat(overlay): text-free capsule — white waveform, light sweep, check, red edge, amber no-speech
- feat(overlay): pure drawing math for falloff, resting floor, light sweep
- feat(overlay): no-speech notification latch, fires on all windowed paths
- feat(overlay): add NoSpeech phase and text-free capsule labels

* Wed Jul 22 2026 Voisu maintainers <voisu@example.invalid> - 0.4.1-1
- fix(tests): serialize restart in the fake systemctl stub

* Wed Jul 22 2026 Voisu maintainers <voisu@example.invalid> - 0.4.0-1
- fix(overlay): address waveform review round 1
- feat(overlay): replace the glyph meter with a live audio bar meter

* Wed Jul 22 2026 Voisu maintainers <voisu@example.invalid> - 0.3.0-1
- fix: converge round-2 review — CI hermeticity and fallback/notifier fixes
- fix: address code-review findings on x11-cross-distro
- feat: detect display session at runtime and pick working tools

* Wed Jul 22 2026 Voisu maintainers <voisu@example.invalid> - 0.2.0-1
- fix(setup): address masked-echo review findings
- feat(setup): masked echo and confirmation for interactive key entry
- chore: move agent-workflow scaffolding out of the public tree
- docs: log benchmark rows 200-201 (version-bump dispatches)
- ci: remove literal expression syntax from version-bump run comment
- ci: address version-bump review — drop --offline, marker-anchored range, %%%% escaping
- ci: add per-merge automatic version-bump workflow

* Tue Jul 21 2026 Voisu maintainers <voisu@example.invalid> - 0.1.1-1
- Stable Global Shortcuts session identity: the Trigger Key binds once and
  survives daemon restarts instead of re-prompting every start (PR #76).
- Ship a desktop entry so portals can resolve a stable app id (PR #76).
- Provision config/state directories via systemd so a fresh home can start
  the service (fixes status=226/NAMESPACE on first run, PR #77).
- voisu doctor: probe the GlobalShortcuts portal interface and surface a
  failed service unit with a journalctl pointer (PR #77).

* Thu Jul 16 2026 Voisu maintainers <voisu@example.invalid> - 0.1.0-1
- Fedora release candidate package; exact commit is recorded in Release.
