# Builds the workspace: upstream's gliff, gliff-server and gliff-probe plus the
# GNOME crates (pipewire and the bindgen hook are for gnome-capture).
# Dependencies follow pkgbuild/PKGBUILD in this repository.
{ lib
, rustPlatform
, pkg-config
, nasm
, wrapGAppsHook4
, gtk4
, libadwaita
, libva
, libdrm
, libgbm
, libxkbcommon
, dbus
, pipewire
, vulkan-loader
, wayland
, openssh
}:

let
  version = (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.package.version;
in
rustPlatform.buildRustPackage {
  pname = "gliff";
  inherit version;

  src = lib.cleanSourceWith {
    src = ../.;
    filter = path: type:
      let base = baseNameOf path; in
      !(base == "target" || base == ".git" || base == "nix" || base == "flake.nix" || base == "flake.lock");
  };

  cargoLock.lockFile = ../Cargo.lock;

  # This fork is VexDesk (#45). The window title and the paste notifications
  # name the app in upstream's files, so they are renamed here at build time
  # rather than edited in git, which keeps upstream merges conflict-free. If
  # upstream changes one of these lines, --replace-fail stops the build: update
  # the old text here. Ids (binary, app id, icon, desktop file) stay gliff.
  postPatch = ''
    substituteInPlace crates/gliff/src/main.rs \
      --replace-fail '"{} — Gliff"' '"{} — VexDesk"' \
      --replace-fail '.title("Gliff")' '.title("VexDesk")' \
      --replace-fail 'set_title(Some("Gliff"))' 'set_title(Some("VexDesk"))'
    substituteInPlace crates/gliff-server/src/notify.rs \
      --replace-fail 'const APP: &str = "gliff";' 'const APP: &str = "VexDesk";'
  '';

  nativeBuildInputs = [ pkg-config nasm wrapGAppsHook4 rustPlatform.bindgenHook ];
  buildInputs = [ gtk4 libadwaita libva libdrm libgbm libxkbcommon dbus pipewire vulkan-loader wayland ];

  # Unit tests only; the hardware paths are covered by scripts/e2e.sh, which
  # needs a Hyprland session and a GPU.
  doCheck = true;

  postInstall = ''
    install -Dm644 LICENSE "$out/share/licenses/gliff/LICENSE"
    install -Dm644 NOTICE "$out/share/licenses/gliff/NOTICE"
    # VexDesk's icon, under the name the viewer and its entry look up (gliff).
    install -Dm644 crates/vexdesk/assets/vexdesk.svg "$out/share/icons/hicolor/scalable/apps/gliff.svg"
    install -Dm644 pkgbuild/gliff.desktop "$out/share/applications/gliff.desktop"
    # The entry is upstream's: it is Omarchy-only and calls the app Remote Omarchy;
    # this fork serves GNOME too and is VexDesk. Ids stay gliff (app id, icon).
    substituteInPlace "$out/share/applications/gliff.desktop" \
      --replace-fail "Name=Remote Omarchy" "Name=VexDesk" \
      --replace-fail "another Omarchy machine over SSH" "a Hyprland or GNOME session over SSH" \
      --replace-fail "ssh;omarchy;hyprland;" "ssh;hyprland;gnome;"
    install -Dm644 docs/hardware-quirks.md "$out/share/doc/gliff/hardware-quirks.md"
  '';

  # The Vulkan loader is opened with dlopen, which the RPATH shrink in the
  # fixup phase would drop. Link it for real on the actual executables (the
  # GApps hook has already turned bin/<name> into a wrapper script).
  postFixup = ''
    for bin in gliff gliff-server gliff-probe gliff-gnome-dmabuf-probe; do
      patchelf --add-needed libvulkan.so.1 --add-rpath ${lib.makeLibraryPath [ vulkan-loader ]} "$out/bin/.$bin-wrapped"
    done
  '';

  # ssh is how the viewer reaches gliff-server.
  preFixup = ''
    gappsWrapperArgs+=(--prefix PATH : ${lib.makeBinPath [ openssh ]})
  '';

  meta = {
    description = "Remote desktop over SSH with GPU H.264 and 4:4:4 colour";
    homepage = "https://github.com/VictoryTek/gliff";
    license = with lib.licenses; [ mit bsd2 ];
    platforms = [ "x86_64-linux" "aarch64-linux" ];
    mainProgram = "gliff";
  };
}
