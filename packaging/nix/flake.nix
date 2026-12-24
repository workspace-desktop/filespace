{
  description = "Filespace: a fast, keyboard- and mouse-friendly file manager for Linux";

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
          filespace = pkgs.rustPlatform.buildRustPackage {
            pname = "filespace";
            version = "0.1.0";
            src = ../..;
            cargoLock.lockFile = ../../Cargo.lock;
            cargoBuildFlags = [ "--bin" "filespace" ];
            cargoTestFlags = [ "--bin" "filespace" ];

            nativeBuildInputs = with pkgs; [
              makeWrapper
              python3
            ];

            nativeCheckInputs = with pkgs; [
              git
            ];

            postInstall = ''
              install -Dm644 packaging/filespace.desktop $out/share/applications/filespace.desktop
              install -Dm644 packaging/filespace.svg $out/share/icons/hicolor/scalable/apps/filespace.svg
              install -m644 packaging/icons/*.svg $out/share/icons/hicolor/scalable/apps/
              install -Dm644 packaging/filespace.metainfo.xml \
                $out/share/metainfo/org.workspacedesktop.Filespace.metainfo.xml
              install -Dm644 -t $out/share/licenses/filespace LICENSE
              python3 scripts/third-party-licenses.py > $out/share/licenses/filespace/THIRD-PARTY-LICENSES.txt
              wrapProgram $out/bin/filespace \
                --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath runtimeLibs}" \
                --prefix PATH : "${pkgs.lib.makeBinPath runtimeBins}"
            '';

            meta = with pkgs.lib; {
              description = "Fast, keyboard- and mouse-friendly file manager for Linux";
              homepage = "https://github.com/workspace-desktop/filespace";
              license = licenses.asl20;
              mainProgram = "filespace";
              platforms = platforms.linux;
            };
          };

          default = self.packages.${pkgs.system}.filespace;
        });
    };
}
