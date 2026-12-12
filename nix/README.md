# Nix Packaging and Maintenance Guide

> **Not supported by this fork.** This fork publishes only the Windows x64
> portable package. The Nix packaging here is legacy, is not maintained, and is
> not verified by the repository's continuous integration. Do not use it as an
> installation channel.
>

This directory contains the Nix packaging and NixOS module definitions for OxideTerm:

- `package.nix`: Package derivation definition using `pkgs.rustPlatform.buildRustPackage`.
- `module.nix`: NixOS module definition (`programs.oxideterm`).
- `../flake.nix`: Nix Flake exposing default packages, dev shells, overlays, NixOS modules, and checks.

## Common Commands

```sh
# Build the default OxideTerm package
nix build .#oxideterm -L --show-trace

# Run OxideTerm directly from the flake
nix run .#oxideterm

# Check all flake outputs and packages
nix flake check -L

# Enter the Nix development shell
nix develop
```

## Git Dependency Hash Synchronization

### Why `outputHashes` Is Required

Nix builds Rust packages in an isolated network sandbox. During the build:
1. Standard crates from `crates.io` have their checksums recorded directly in `Cargo.lock`. Nix uses these checksums to verify downloaded crates.
2. Git dependencies (such as `russh`) are cloned as fixed-output derivations. Because `Cargo.lock` only records Git commit SHAs (and not Nix tree SHA-256 hashes), Nix requires explicit hashes in `cargoLock.outputHashes` inside `nix/package.nix`.

If a Git dependency commit is bumped or added in `Cargo.toml` / `Cargo.lock` without updating `nix/package.nix`, Nix will fail with a fixed-output derivation hash mismatch:

```text
error: hash mismatch in fixed-output derivation '/nix/store/...-russh-...drv':
  specified: sha256-o9p0ocNLF0QigbvykApRF+OyVbJ9aFgybaf8I+f17Do=
  got:       sha256-ymdLCqupKWdxM96nGE80sOkmorwd99uvJ2bRazA4IYs=
```

### Dependency Update Workflow

Whenever modifying, bumping, or adding a Git dependency in `Cargo.toml`:

1. Update `Cargo.toml` and generate the updated `Cargo.lock` (`cargo check` or `cargo update -p <crate>`).
2. Run the local Nix build to detect any missing or changed hashes:
   ```sh
   nix build .#oxideterm -L --show-trace
   ```
3. If Nix reports a hash mismatch:
   - Verify that the locked Git commit in `Cargo.lock` matches the expected upstream revision.
   - Update the matching crate entry in `nix/package.nix` under `cargoLock.outputHashes` using the `got:` hash from the Nix error output.
4. Run the full build and flake checks to ensure clean completion:
   ```sh
   nix build .#oxideterm -L --show-trace
   nix flake check -L
   ```

## Package Verification

The Nix package build is not automated in this fork. Verify it locally before a release or when a Nix expression, the flake lock, a crate manifest, or the Cargo lock changes:

```sh
nix build .#oxideterm -L --show-trace
nix flake check -L
```

Both commands must complete cleanly. The Nix expression builds with the repository `Cargo.lock`, so a stale lock file fails the build; keep the lock file in sync with the manifests.
