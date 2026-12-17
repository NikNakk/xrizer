#!/bin/bash
# Build the Windows OpenVR runtime (64-bit openvr_api.dll and bin/vrclient_x64.dll, 32-bit
# bin/vrclient.dll) in an Ubuntu 24.04 container with the same packages and toolchain as the
# release build, so a local build matches CI's: Ubuntu's mingw-w64 (msvcrt runtime, DWARF
# unwinding on i686) and rustup's stable Rust. Host mingw toolchains differ (Homebrew's links
# UCRT and its i686 unwinder is SJLJ, which Rust's i686-pc-windows-gnu target cannot link).
#
# Usage: scripts/build-windows-docker.sh [x86_64|i686]...   (default: both)
# Output: target/docker/<target>/release/ (kept apart from host builds in target/).
# Environment: XRIZER_DOCKER_PLATFORM, e.g. linux/amd64 to build on CI's architecture
#              (emulated on Apple silicon; the default is the host's).
#              XRIZER_SOURCE, the source tree to build (default: this script's checkout).
set -euo pipefail

root=$(cd "${XRIZER_SOURCE:-$(dirname "$0")/..}" && pwd)
image=xrizer-windows-build:ubuntu-24.04
platform=${XRIZER_DOCKER_PLATFORM:+--platform=$XRIZER_DOCKER_PLATFORM}
arches=("$@")
[[ ${#arches[@]} -gt 0 ]] || arches=(x86_64 i686)
for arch in "${arches[@]}"; do
  [[ $arch == x86_64 || $arch == i686 ]] || { echo "Unknown target: $arch" >&2; exit 2; }
done

# shellcheck disable=SC2086
docker build $platform -t "$image" - <<'DOCKERFILE'
FROM ubuntu:24.04
RUN apt-get update && apt-get install --no-install-recommends -y \
      ca-certificates curl git cmake ninja-build pkg-config mingw-w64 glslc clang libclang-dev \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable \
      --target x86_64-pc-windows-gnu --target i686-pc-windows-gnu \
    && mkdir -p /cargo/registry && chmod -R a+rwX /cargo
DOCKERFILE

# The registry cache is a named volume; the container builds as the caller so the output in
# target/docker belongs to them.
# shellcheck disable=SC2086
docker run --rm $platform \
  --user "$(id -u):$(id -g)" \
  -e HOME=/tmp -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/src/target/docker \
  -v xrizer-cargo-registry:/cargo/registry \
  -v "$root":/src -w /src \
  "$image" bash -euo pipefail -c '
    for arch in "$@"; do
      cargo xbuild --locked --release --target "$arch-pc-windows-gnu" --no-default-features
    done' build "${arches[@]}"

for arch in "${arches[@]}"; do
  out="$root/target/docker/$arch-pc-windows-gnu/release"
  if [[ $arch == x86_64 ]]; then
    ls -l "$out/openvr_api.dll" "$out/bin/vrclient_x64.dll"
  else
    ls -l "$out/bin/vrclient.dll"
  fi
done
