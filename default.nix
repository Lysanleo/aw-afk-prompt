{
  lib,
  rustPlatform,
  makeWrapper,
  pkg-config,
  fontconfig,
  wayland,
  libxkbcommon,
  libnotify,
}:

rustPlatform.buildRustPackage {
  pname = "aw-afk-prompt";
  version = "0.1.0";

  src = lib.cleanSourceWith {
    src = ./.;
    filter =
      path: type:
      lib.cleanSourceFilter path type
      && !(builtins.elem (builtins.baseNameOf path) [
        "target"
        "devenv.nix"
        "devenv.yaml"
        "devenv.lock"
        ".devenv"
        ".direnv"
        ".envrc"
        ".github"
        ".jj"
        "flake.nix"
        "flake.lock"
      ]);
  };

  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [
    makeWrapper
    pkg-config
  ];

  buildInputs = [
    fontconfig
  ];

  postFixup = ''
    wrapProgram "$out/bin/aw-afk-prompt" \
      --prefix LD_LIBRARY_PATH : ${
        lib.makeLibraryPath [
          wayland
          libxkbcommon
          fontconfig.lib
        ]
      } \
      --prefix PATH : ${lib.makeBinPath [ libnotify ]}
  '';

  meta = {
    description = "Lightweight CPUI-based AFK activity prompt and daemon for ActivityWatch";
    homepage = "https://github.com/Lysanleo/aw-afk-prompt";
    license = lib.licenses.mit;
    mainProgram = "aw-afk-prompt";
    platforms = lib.platforms.linux;
  };
}
