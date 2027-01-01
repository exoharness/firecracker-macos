#!/bin/bash
# Makes the disk of the test VMs, build/guest/rootfs.ext4, with Docker.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p build/guest
docker run --rm --platform linux/arm64 --volume "$PWD/build/guest:/out" node:22-bookworm-slim bash -euc '
  apt-get update -qq && apt-get install -y -qq --no-install-recommends ca-certificates e2fsprogs python3 > /dev/null
  install -m 4755 /bin/bash /usr/local/bin/root-bash  # for tests that need root
  mkdir -p /home/exo/workspace && chown -R 10001:10001 /home/exo
  mkdir /image && tar -C / --one-file-system --exclude=./image --exclude=./out -c . | tar -C /image -x
  rm -f /out/rootfs.ext4
  mkfs.ext4 -q -d /image /out/rootfs.ext4 4G'
