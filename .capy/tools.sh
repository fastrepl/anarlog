#!/usr/bin/env bash
# Installs the toolchain Anarlog development uses on a Capy machine: the repository's own
# Linux bootstrap plus the CI pins. Idempotent, so refresh can rerun it.
set -euo pipefail
cd "$(dirname "$0")/.."
. .capy/lib.sh

mkdir -p "$HOME/.local/bin"

# 1. Native build packages, then process-compose, dprint, Supabase, Stripe, Task, Infisical
#    and dasel. Both are the repository's own setup-linux.sh steps; a present CLI is skipped.
bash scripts/setup-linux-others.sh
bash scripts/setup-devtools.sh

# 2. Node at CI's version ahead of the image's on every shell's PATH. pnpm resolves from
#    package.json#packageManager through corepack.
set +u
. "$NVM_DIR/nvm.sh"
nvm install "$NODE_VERSION" >/dev/null
set -u
node_bin="$NVM_DIR/versions/node/v$NODE_VERSION/bin"
for bin in node npm npx corepack; do
  ln -sfn "$node_bin/$bin" "$HOME/.local/bin/$bin"
done

# 3. Rust: the root rust-toolchain.toml and the desktop app's newer GPUI pin.
rustup toolchain install
(cd apps/desktop-gpui && rustup toolchain install)

# 4. doxxer, which the release workflows install for the doxxer.*.toml configs.
command -v doxxer >/dev/null 2>&1 ||
  curl --proto '=https' --tlsv1.2 -LsSf https://github.com/karlis-vagalis/doxxer/releases/download/v0.7.0/doxxer-installer.sh | sh

# 5. PowerShell, which GitHub's Ubuntu runners ship and ci.yaml's release-provenance tests spawn.
POWERSHELL_VERSION=7.7.0
if [ "$(pwsh --version 2>/dev/null)" != "PowerShell $POWERSHELL_VERSION" ]; then
  case "$(uname -m)" in
    aarch64 | arm64) pwsh_arch=arm64 ;;
    *) pwsh_arch=x64 ;;
  esac
  pwsh_dir="$HOME/.local/share/powershell"
  rm -rf "$pwsh_dir" && mkdir -p "$pwsh_dir"
  curl -fsSL "https://github.com/PowerShell/PowerShell/releases/download/v$POWERSHELL_VERSION/powershell-$POWERSHELL_VERSION-linux-$pwsh_arch.tar.gz" |
    tar -xz -C "$pwsh_dir"
  chmod +x "$pwsh_dir/pwsh"
  ln -sfn "$pwsh_dir/pwsh" "$HOME/.local/bin/pwsh"
fi

# 6. Service CLIs: Vercel, Cloudflare, Supabase, Sentry, PostHog, Linear and Notion. Each
#    wrapper in ~/.local/bin runs the real binary under `infisical run` with the agent tokens
#    in Infisical char dev:/agents, so no token lands on disk or in any other process's env.
#    PostHog is pointed at the Anarlog project instead of the folder's Char default.
service_clis="$HOME/.local/opt/service-clis"
service_cli_names=(vercel wrangler sentry-cli posthog-cli linear ntn)
for cli in "${service_cli_names[@]}"; do
  [ -x "$service_clis/bin/$cli" ] && continue
  npm install --global --prefix "$service_clis" --silent --no-fund --no-audit \
    vercel wrangler @sentry/cli @posthog/cli @schpet/linear-cli ntn
  break
done
for target in "${service_cli_names[@]/#/$service_clis/bin/}" /usr/local/bin/supabase; do
  cli="$(basename "$target")"
  overrides=""
  [ "$cli" = posthog-cli ] && overrides="POSTHOG_CLI_PROJECT_ID=113410"
  rm -f "$HOME/.local/bin/$cli"
  printf '#!/usr/bin/env bash\nexec infisical run --silent --log-level=warn --env=dev --path=/agents --projectId=10fe4b8f-57b2-4cb5-824d-05f15086299c -- env %s %q "$@"\n' \
    "$overrides" "$target" >"$HOME/.local/bin/$cli"
  chmod +x "$HOME/.local/bin/$cli"
done

for cli in node pnpm bun rustc dprint stripe task infisical doxxer pwsh; do
  printf '%-16s %s\n' "$cli" "$("$cli" --version 2>/dev/null | head -n1)"
done
for target in "${service_cli_names[@]/#/$service_clis/bin/}" /usr/local/bin/supabase; do
  printf '%-16s %s\n' "$(basename "$target")" "$("$target" --version 2>/dev/null | head -n1)"
done
printf '%-16s %s\n' process-compose "$(process-compose version --short 2>/dev/null | head -n1)"
printf '%-16s %s\n' dasel "$(dasel version 2>/dev/null | head -n1)"
printf '%-16s %s\n' rustc-desktop "$(cd apps/desktop-gpui && rustc --version)"
