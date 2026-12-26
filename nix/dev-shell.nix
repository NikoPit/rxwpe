{
  lib,
  stdenv,
  mkShell,
  callPackage,
  cargo,
  rustc,
  rustfmt,
  clippy,
  swift,
  pkg-config,
  ffmpeg,
}:

mkShell (
  {
    packages = [
      cargo
      rustc
      rustfmt
      clippy
      pkg-config
      ffmpeg
    ]
    ++ lib.optionals stdenv.hostPlatform.isDarwin [ swift ];
  }
  // lib.optionalAttrs stdenv.hostPlatform.isLinux {
    LD_LIBRARY_PATH = lib.makeLibraryPath (callPackage ./runtime-libraries.nix { });
  }
)
