#!/usr/bin/env bash
# Builds the daemon from this checkout, for this machine: deploy/build.sh VERSION FOLDER
# The installer of the panel and the container image use it. Needs no root, but a C compiler.
# Rust is downloaded once into $AIRLINK_TOOLS and reused.
set -Eeuo pipefail
version=$1 out=$2
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
tools=${AIRLINK_TOOLS:-$root/.dev/tools}
mkdir -p "$tools" "$out"
export RUSTUP_HOME=$tools/rustup CARGO_HOME=$tools/cargo CARGO_TARGET_DIR=$tools/target
export PATH=$CARGO_HOME/bin:$PATH
[[ -x $CARGO_HOME/bin/rustup ]] || { echo "Downloading Rust"; curl -fsSL --proto '=https' --retry 3 https://sh.rustup.rs | sh -s -- -y --quiet --no-modify-path --profile minimal --default-toolchain none; }
# The compiler needs about 1 GB for each file it works on at the same time.
mem=$(awk '/MemAvailable/{print int($2/1048576)}' /proc/meminfo); jobs=$(nproc)
((jobs <= mem)) || jobs=$((mem > 0 ? mem : 1))
echo "Building the daemon. The first time takes several minutes."
# Without optimization across libraries the build is much faster and the program a little larger.
(cd "$root" && CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release --locked --quiet -j "$jobs" -p airlinkd)
cp "$CARGO_TARGET_DIR/release/airlinkd" "$root/LICENSE" "$out/"
# The daemon reads its version from this file.
echo "$version" >"$out/version"
