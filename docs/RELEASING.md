# Releasing Resonance

## Publish the GitHub release

1. Update `version` under `[workspace.package]` in `Cargo.toml`.
2. On Windows, run `cargo build --release -p resonance-app` to refresh `Cargo.lock`.
   Commit the version bump and lockfile together.
3. Tag the release commit and push the tag. For version `1.2.3`, run
   `git tag -a v1.2.3 -m "Resonance 1.2.3"` and `git push origin v1.2.3`.
   The workflow requires the tag to match the workspace version with a `v` prefix.

The workflow builds with the lockfile on `windows-latest` and attaches two files
to the GitHub Release for the tag. Release archives are built with the `switching`
and `app-routing` features so the app can enable default-device switching and
per-app output when Windows supports them.

- `resonance-<version>-x86_64-windows.zip` contains `resonance-app.exe`,
  `LICENSE-MIT`, `LICENSE-APACHE`, and `README.md` at the archive root.
- `resonance-<version>-x86_64-windows.zip.sha256` contains the ZIP's SHA-256 digest
  followed by the ZIP filename.

## Submit to WinGet

1. Copy the three [manifest templates](../packaging/winget/) into a directory
   for the release. Replace `{{VERSION}}` in all three files with the release
   version without `v`. In the installer manifest, replace `{{URL}}` with the
   direct download URL of the released ZIP and `{{SHA256}}` with the 64 hex
   digits from the checksum file.
2. Run `winget validate --manifest <manifest-directory>` on the filled directory.
3. Submit it with `wingetcreate submit <manifest-directory>`, or open a pull
   request to `microsoft/winget-pkgs` with all three files under
   `manifests/a/AyberkArda/Resonance/<version>/`.
   [WinGetCreate submit](https://github.com/microsoft/winget-create/blob/main/doc/submit.md)
   and [manual submission](https://learn.microsoft.com/en-us/windows/package-manager/package/repository).
