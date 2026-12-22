{
  description = "Cockpit: a fast, keyboard- and mouse-friendly file manager for Linux";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs:
        let
          runtimeLibs = with pkgs; [
            libGL
            libxkbcommon
            wayland
            xorg.libX11
            xorg.libXcursor
            xorg.libXi
            xorg.libXrandr
            mpv-unwrapped
            libopenmpt
          ];
          runtimeBins = with pkgs; [
            ffmpeg
            poppler_utils
            libarchive
          ];
        in
        {
          cockpit-file-manager = pkgs.rustPlatform.buildRustPackage {
            pname = "cockpit-file-manager";
            version = "0.1.0";
            src = ../..;
            cargoLock.lockFile = ../../Cargo.lock;
            cargoBuildFlags = [ "--bin" "cockpit" ];
            cargoTestFlags = [ "--bin" "cockpit" ];

            nativeBuildInputs = with pkgs; [
              makeWrapper
            ];

            nativeCheckInputs = with pkgs; [
              git
            ];

            postInstall = ''
              install -Dm644 packaging/cockpit.desktop $out/share/applications/cockpit.desktop
              install -Dm644 packaging/cockpit.svg $out/share/icons/hicolor/scalable/apps/cockpit.svg
              install -m644 packaging/icons/*.svg $out/share/icons/hicolor/scalable/apps/
              install -Dm644 packaging/cockpit.metainfo.xml \
                $out/share/metainfo/io.github.silas_vogt_softwaresystem.Cockpit.metainfo.xml
              wrapProgram $out/bin/cockpit \
                --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath runtimeLibs}" \
                --prefix PATH : "${pkgs.lib.makeBinPath runtimeBins}"
            '';

            meta = with pkgs.lib; {
              description = "Fast, keyboard- and mouse-friendly file manager for Linux";
              homepage = "https://github.com/Silas-Vogt-Softwaresystem/Cockpit";
              license = licenses.asl20;
              mainProgram = "cockpit";
              platforms = platforms.linux;
            };
          };

          default = self.packages.${pkgs.system}.cockpit-file-manager;
        });
    };
}
