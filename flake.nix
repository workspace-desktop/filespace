{
  description = "Filespace, a file manager for Linux";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs =
    { self, nixpkgs }:
    let
      each = nixpkgs.lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
      ];
      pkgs = each (system: nixpkgs.legacyPackages.${system});
    in
    {
      packages = each (system: rec {
        filespace = pkgs.${system}.callPackage ./packaging/nix/package.nix { };
        default = filespace;
      });

      formatter = each (system: pkgs.${system}.nixfmt);
    };
}
