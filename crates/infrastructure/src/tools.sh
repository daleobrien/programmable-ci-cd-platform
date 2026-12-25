#!/bin/bash
# What every job's machine has. Jobs run as `pipe`, who can't become root.
set -euxo pipefail
export DEBIAN_FRONTEND=noninteractive

# The first start of an Ubuntu image can still be busy with packages.
cloud-init status --wait || true
apt-get -o DPkg::Lock::Timeout=300 update
apt-get -o DPkg::Lock::Timeout=300 install -y --no-install-recommends \
  binaryen build-essential ca-certificates clang cmake curl git jq libssl-dev lld \
  nodejs npm pkg-config python3 python3-pip python3-venv rsync unzip xz-utils zip zstd

useradd --create-home --shell /bin/bash pipe

export RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
curl -fsS --proto '=https' https://sh.rustup.rs |
  sh -s -- -y --no-modify-path --profile minimal --component clippy --component rustfmt
# A job adds the toolchain that its own repository names.
chown -R pipe: /opt/rustup
ln -s /opt/cargo/bin/* /usr/local/bin/

# A machine does one job and goes, so nothing should start by itself.
# One at a time, as a minimal image may not have them all.
# The agent is AWS's way in, which a machine has no credentials for. It's not
# stopped here, as it is what runs this.
agent=snap.amazon-ssm-agent.amazon-ssm-agent.service
for unit in apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service \
  motd-news.timer man-db.timer "$agent"; do
  systemctl disable "$unit" || true
done
if systemctl is-enabled --quiet "$agent"; then exit 1; fi

# Otherwise every machine updates its list of packages when it starts, to
# install some for a language. Jobs are given theirs by the launcher.
echo 'locale: false' >/etc/cloud/cloud.cfg.d/99-pipe.cfg
apt-get clean

# The way a job will have them.
runuser -u pipe -- env -i HOME=/home/pipe PATH=/usr/local/bin:/usr/bin:/bin \
  RUSTUP_HOME=/opt/rustup bash -euxc '
    cargo --version; cargo clippy --version; cargo fmt --version
    git --version; cc --version; python3 --version; node --version; npm --version
    if sudo -n true; then exit 1; fi
  '
