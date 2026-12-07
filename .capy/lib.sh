# Shared helpers for the Capy Setup scripts. Sourced, never run.

ANARLOG_CAPY_STATE="$HOME/.cache/anarlog-capy"
# The Node version every workflow's setup-node and .github/actions/pnpm_install use.
NODE_VERSION=22.23.4
export NVM_DIR="${NVM_DIR:-/usr/local/share/nvm}"
export PATH="$HOME/.local/bin:$PATH"

# Every file that changes what an install produces: lockfile, manifests, patches, toolchain
# pins, the repository's Linux bootstrap and the tool installer itself.
install_inputs_hash() {
  {
    cat pnpm-lock.yaml pnpm-workspace.yaml package.json rust-toolchain.toml \
      apps/desktop-gpui/rust-toolchain.toml scripts/setup-linux-others.sh \
      scripts/setup-devtools.sh .capy/tools.sh .capy/lib.sh
    find patches -type f -print0 | sort -z | xargs -0 cat
  } | sha256sum | cut -d' ' -f1
}
