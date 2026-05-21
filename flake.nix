{
  description = "litebox - Rust-based security-focused sandboxing library OS";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";

    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    crane = {
      url = "github:ipetkov/crane";
    };
  };

  outputs = { self, nixpkgs, flake-utils, fenix, crane }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };

        # Resolve the toolchain via fenix using the channel declared in
        # rust-toolchain.toml. Using `fromToolchainName` (rather than
        # `fromToolchainFile`) gives us a structured toolchain we can pull
        # individual components off — needed because the toolchain file
        # doesn't request `rust-src` (required by rust-analyzer to load the
        # sysroot) or `rust-analyzer` itself. Works for "stable" / "beta" /
        # "nightly", dated nightlies ("nightly-2024-09-01"), and pinned
        # versions ("1.78.0").
        rustChannel = fenix.packages.${system}.fromToolchainName {
          name = (builtins.fromTOML
            (builtins.readFile ./rust-toolchain.toml)).toolchain.channel;
          # Update this hash when the channel in rust-toolchain.toml
          # changes. Set to pkgs.lib.fakeSha256 and rebuild to see the
          # correct value in the error message.
          sha256 = "sha256-gh/xTkxKHL4eiRXzWv8KP7vfjSk61Iq48x47BEDFgfk=";
        };

        rustToolchain = rustChannel.withComponents [
          "cargo"
          "rustc"
          "rust-std"
          "rustfmt"
          "clippy"
          "rust-src"
          "rust-analyzer"
        ];

        # Crane lib bound to the project toolchain, ready for future
        # `craneLib.buildPackage { ... }` invocations.
        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
      in
      {
        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            rustToolchain
            pkg-config
            openssl
            cargo-nextest
            bacon
            # gcc + glibc.static let you build the C test programs under
            # litebox_runner_linux_userland/tests/ (which use `-static`).
            # glibc.static
          ];

          # glibc.static must go on LIBRARY_PATH, NOT in buildInputs.
          #
          # cc-wrapper turns every buildInput into a -L flag prepended to
          # NIX_LDFLAGS, ahead of the default -L for glibc.out. ld searches
          # -L directories in order and, within each directory, tries libc.so
          # before libc.a before moving on -- it does NOT scan all directories
          # for libc.so first. So with glibc.static in buildInputs, ld hits the
          # static dir first, finds no libc.so there, and picks libc.a even in
          # default (-Bdynamic) mode. The result is a half-static link that
          # breaks on __tls_get_addr / ld-linux.so (normally pulled in via
          # libc.so's linker script) and triggers the "getaddrinfo in
          # statically linked applications" warnings baked into libc.a.
          #
          # LIBRARY_PATH is searched *after* explicit -L flags, so dynamic
          # links find libc.so in glibc.out first and are unaffected, while
          # `gcc -static` (which forces -Bstatic and ignores .so files) falls
          # through to here and picks up libc.a as intended.
          LIBRARY_PATH = "${pkgs.glibc.static}/lib";

          # Required for rust-bindgen to find libclang.
          LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
        };

        # Expose for downstream / future package outputs.
        packages.rustToolchain = rustToolchain;
        legacyPackages.craneLib = craneLib;
      });
}
