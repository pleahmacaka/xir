{
  description = "Xir: agent-first systems language over LLVM IR";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      devShells = forAll (pkgs:
        let llvm = pkgs.llvmPackages_18; in {
          default = pkgs.mkShell {
            packages = [ pkgs.rustc pkgs.cargo pkgs.clippy llvm.llvm llvm.llvm.dev pkgs.libffi pkgs.libxml2 pkgs.zlib pkgs.zstd ];
            # llvm-sys finds llvm-config here; prefer-dynamic links libLLVM.so
            LLVM_SYS_180_PREFIX = "${llvm.llvm.dev}";
          };
        });
    };
}
