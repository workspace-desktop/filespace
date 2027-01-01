# Filespace for NixOS. ../stage.sh decides which files the package has, as for every other
# distribution.
{
  lib,
  stdenv,
  rustPlatform,
  makeBinaryWrapper,
  python3,
  _7zz,
  ffmpeg,
  libGL,
  libarchive,
  libopenmpt,
  libx11,
  libxcursor,
  libxi,
  libxkbcommon,
  mpv-unwrapped,
  pkg-config,
  poppler-utils,
  wayland,
  zstd,
}:

let
  root = ../..;
  # The program opens these by their file name, so the linker doesn't write them down.
  opens = [
    libGL
    libopenmpt
    libx11
    libxcursor
    libxi
    libxkbcommon
    mpv-unwrapped
    wayland
  ];
  # Previews and archives need these. Others with the same name in PATH come first.
  runs = [
    _7zz
    ffmpeg
    libarchive
    poppler-utils
  ];
in
rustPlatform.buildRustPackage {
  pname = "filespace";
  inherit ((lib.importTOML (root + "/Cargo.toml")).package) version;

  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/LICENSE")
      (root + "/assets")
      (root + "/packaging")
      (root + "/scripts/third-party-licenses.py")
      (root + "/src")
      (root + "/vendor")
    ];
  };
  cargoLock.lockFile = root + "/Cargo.lock";
  cargoBuildFlags = [
    "--bin"
    "filespace"
  ];

  nativeBuildInputs = [
    makeBinaryWrapper
    pkg-config
    python3
  ];
  # (nixpkgs has Rust programs use this one instead of their own copy)
  buildInputs = [ zstd ];
  postPatch = ''
    patchShebangs packaging/stage.sh scripts/third-party-licenses.py
  '';
  # The tests need the tools and folders of a usual system. Our CI runs them there.
  doCheck = false;

  installPhase = ''
    runHook preInstall
    packaging/stage.sh "$TMPDIR/stage" --prefix "$out" \
      --bin "target/${stdenv.hostPlatform.rust.cargoShortTarget}/release"
    mkdir -p "$(dirname "$out")"
    mv "$TMPDIR/stage$out" "$out"
    runHook postInstall
  '';
  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath opens} "$out/bin/filespace"
    wrapProgram "$out/bin/filespace" --suffix PATH : ${lib.makeBinPath runs}
  '';

  meta = {
    description = "File manager with split panels, tabs and an Inspector for every file";
    homepage = "https://github.com/workspace-desktop/filespace";
    license = lib.licenses.gpl3Only;
    mainProgram = "filespace";
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
  };
}
