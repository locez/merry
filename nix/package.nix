{
  lib,
  stdenv,
  rustPlatform,
  installShellFiles,
  pkg-config,
  aws-lc,
  oniguruma,
  sqlite,
}:

let
  cargoToml = builtins.fromTOML (builtins.readFile ../Cargo.toml);
in
rustPlatform.buildRustPackage {
  pname = "merry";
  version = cargoToml.workspace.package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      (lib.fileset.fromSource (lib.cleanSource ../crates))
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  cargoBuildFlags = [
    "--package"
    "merry-cli"
    "--bin"
    "merry"
  ];
  doCheck = false;

  nativeBuildInputs = [
    installShellFiles
    pkg-config
  ];
  buildInputs = [
    aws-lc
    oniguruma
    sqlite
  ];

  postInstall = lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    installShellCompletion --cmd merry \
      --bash <($out/bin/merry completions bash) \
      --fish <($out/bin/merry completions fish) \
      --zsh <($out/bin/merry completions zsh)
  '';

  meta = {
    description = "A lightweight terminal coding agent (CLI & interactive TUI)";
    homepage = "https://github.com/locez/merry";
    license = with lib.licenses; [
      asl20
      mit
    ];
    mainProgram = "merry";
    platforms = [
      "aarch64-darwin"
      "aarch64-linux"
      "x86_64-linux"
    ];
  };
}
