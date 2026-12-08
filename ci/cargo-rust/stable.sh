#!/bin/bash
# Prints the Cargo branch of the current stable Rust release, as
# `rust-1.N.0` (point releases ship from the branch of their minor release).
set -eu
channel=$(curl -fsS https://static.rust-lang.org/dist/channel-rust-stable.toml)
version=$(echo "$channel" |
  awk '/^\[pkg.rust\]/ {found = 1} found && /^version = / {print $3; exit}' |
  tr -d '"')
minor=$(echo "$version" | cut -d. -f2)
echo "rust-1.$minor.0"
