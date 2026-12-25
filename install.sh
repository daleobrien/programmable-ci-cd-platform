#!/usr/bin/env bash
# Sets the platform up on AWS the first time, and lets this repository's
# pipeline deploy it from then on. Run it again to change a setting, or after
# changing crates/infrastructure/src/deployer.rs.
#
#   ./install.sh [--yes] [any option of `pipe-aws install`, such as --max-jobs 4]
set -euo pipefail
cd "$(dirname "$0")"

# The pipeline deploys here too: see .pipe/src/main.rs.
region=ap-southeast-4

fail() {
  echo "error: $*" >&2
  exit 1
}

need() {
  command -v "$1" >/dev/null || fail "$1 is missing; $2"
}

ask() {
  local answer
  read -r -p "$1: " answer || fail "nobody to ask; give it as an option"
  [ -n "$answer" ] || fail "that can't be empty"
  echo "$answer"
}

yes=
if [ "${1:-}" = --yes ]; then
  yes=1
  shift
fi

need rustup "get it from https://rustup.rs"
need zig "get it from https://ziglang.org/download, or: brew install zig"
need cargo-zigbuild "run: cargo install --locked cargo-zigbuild"
need aws "get it from https://aws.amazon.com/cli"
need gh "get it from https://cli.github.com"

account=$(aws sts get-caller-identity --query Account --output text) ||
  fail "sign in to AWS first"
repository=$(gh repo view --json nameWithOwner --jq .nameWithOwner) ||
  fail "sign in to GitHub first, with: gh auth login"
# Not always the plain name: newer repositories have their numbers in it too.
subject=$(gh api "repos/$repository/actions/oidc/customization/sub" \
  --jq 'select(.use_default) | .sub_claim_prefix // empty')
[ -n "$subject" ] ||
  fail "$repository's identity tokens don't start with the repository, so AWS couldn't check them"

# Settings are kept after the first time.
if ! aws cloudformation describe-stacks --region "$region" \
  --stack-name pipe-deployer >/dev/null 2>&1; then
  case " $* " in
    *" --alert-email"*) ;;
    *) set -- "$@" --alert-email "$(ask 'Email for alarms and budget warnings')" ;;
  esac
  case " $* " in
    *" --monthly-dollars"*) ;;
    *) set -- "$@" --monthly-dollars "$(ask 'Warn as spending nears this many US dollars a month')" ;;
  esac
fi

cat <<END

This will create or update the platform:
  AWS account  $account, in $region
  Deployed by  every push to main of $repository
It starts two machines to build images, if those have changed, and costs money.

END
if [ -z "$yes" ]; then
  read -r -p "Go on? [y/N] " answer || answer=
  case "$answer" in
    y | Y | yes) ;;
    *) fail "stopped, and nothing was changed" ;;
  esac
fi

# Gets the Rust that rust-toolchain.toml names, if it isn't there.
rustup toolchain install --no-self-update
cargo run --quiet --locked -p infrastructure -- install \
  --region "$region" --account "$account" --github-subject "$subject" "$@"

role=$(aws cloudformation describe-stacks --region "$region" --stack-name pipe-deployer \
  --query "Stacks[0].Outputs[?OutputKey=='Pipeline'].OutputValue | [0]" --output text)
# Not a key, as only the pipeline can use it. But it has the account in it.
printf %s "$role" | gh secret set AWS_DEPLOY_ROLE --repo "$repository"

echo "Installed. From now on, every push to main deploys."
echo "AWS has emailed a link, if the address is new. Alarms arrive once it's clicked."
