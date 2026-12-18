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
#    wrapper in ~/.local/bin reads only its own CLI's tokens from Infisical char dev:/agents
#    and execs the real binary, so no token lands on disk or reaches another tool's process.
#    Supabase is the binary setup-devtools.sh installs. PostHog reads anarlog dev:/posthog
#    instead, because Anarlog's analytics live in their own project on PostHog's EU cloud.
service_clis="$HOME/.local/opt/service-clis"
declare -A service_cli_keys=(
  [vercel]="VERCEL_TOKEN"
  [wrangler]="CLOUDFLARE_API_TOKEN CLOUDFLARE_ACCOUNT_ID"
  [supabase]="SUPABASE_ACCESS_TOKEN"
  [sentry-cli]="SENTRY_AUTH_TOKEN SENTRY_ORG"
  [posthog-cli]="POSTHOG_CLI_API_KEY POSTHOG_CLI_PROJECT_ID"
  [linear]="LINEAR_API_KEY"
  [ntn]="NOTION_API_TOKEN"
)
declare -A service_cli_paths=([supabase]=/usr/local/bin/supabase)
for cli in "${!service_cli_keys[@]}"; do
  service_cli_paths[$cli]="${service_cli_paths[$cli]:-$service_clis/bin/$cli}"
done
for cli in "${!service_cli_keys[@]}"; do
  [ -x "${service_cli_paths[$cli]}" ] && continue
  npm install --global --prefix "$service_clis" --silent --no-fund --no-audit \
    vercel wrangler @sentry/cli @posthog/cli @schpet/linear-cli ntn
  break
done
for cli in "${!service_cli_keys[@]}"; do
  test -x "${service_cli_paths[$cli]}"
  secret_source="--path=/agents --projectId=10fe4b8f-57b2-4cb5-824d-05f15086299c"
  host_line=""
  if [ "$cli" = posthog-cli ]; then
    secret_source="--path=/posthog --projectId=2c657781-c315-4082-b5e1-33ab5755cfcf"
    host_line="export POSTHOG_CLI_HOST=https://eu.posthog.com"
  fi
  rm -f "$HOME/.local/bin/$cli"
  cat >"$HOME/.local/bin/$cli" <<EOF
#!/usr/bin/env bash
set -euo pipefail
${host_line}
for key in ${service_cli_keys[$cli]}; do
  value="\$(infisical secrets get "\$key" --plain --silent --env=dev ${secret_source})"
  export "\$key=\$value"
done
exec $(printf '%q' "${service_cli_paths[$cli]}") "\$@"
EOF
  chmod +x "$HOME/.local/bin/$cli"
done

for cli in node pnpm bun rustc dprint stripe task infisical doxxer pwsh; do
  printf '%-16s %s\n' "$cli" "$("$cli" --version 2>/dev/null | head -n1)"
done
for cli in "${!service_cli_keys[@]}"; do
  printf '%-16s %s\n' "$cli" "$("${service_cli_paths[$cli]}" --version 2>/dev/null | head -n1)"
done
printf '%-16s %s\n' process-compose "$(process-compose version --short 2>/dev/null | head -n1)"
printf '%-16s %s\n' dasel "$(dasel version 2>/dev/null | head -n1)"
printf '%-16s %s\n' rustc-desktop "$(cd apps/desktop-gpui && rustc --version)"
