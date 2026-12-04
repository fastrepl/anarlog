# anarlog-bin

Arch Linux package for Anarlog, repackaged from the official Linux `.deb` release.
Works on Arch and Arch-based distros such as Omarchy, EndeavourOS, and Manjaro.

## Install

```bash
git clone https://github.com/fastrepl/anarlog.git
cd anarlog/packaging/aur/anarlog-bin
makepkg -si
```

`makepkg` downloads the release `.deb` for your architecture (x86_64 or aarch64),
verifies its checksum, and installs it through pacman.

## Notes

- Anarlog renders through Vulkan when a Vulkan driver is installed and falls back to
  EGL and OpenGL without one. For Vulkan, install `vulkan-icd-loader` and the driver
  for your GPU, such as `vulkan-radeon`, `vulkan-intel`, or `nvidia-utils`.
- The `anarlog-bin` package on the AUR registry is maintained separately from this
  directory.

## Updating

After a stable desktop release has its Linux `.deb` assets on the GitHub Release,
the `desktop_linux_packages.yaml` workflow refreshes this package and the signed APT
repository metadata, then opens a `chore(packaging): publish Linux packages for <version>`
pull request. It never merges; a maintainer reviews and merges that pull request:

```bash
gh workflow run desktop_linux_packages.yaml --ref main -f version=2.0.7
```

To bump by hand:

```bash
node scripts/update-aur-pkgbuild.mjs --version 2.0.7
```

It reads the checksums from that release's published `.sha256` assets and rewrites
`pkgver`, `pkgrel`, and every checksum in both `PKGBUILD` and `.SRCINFO`.

After changing package metadata by hand (dependencies, description, options),
regenerate `.SRCINFO` on an Arch machine so it stays in sync:

```bash
makepkg --printsrcinfo > .SRCINFO
```
