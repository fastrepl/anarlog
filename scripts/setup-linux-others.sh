#!/usr/bin/env bash

. "$(dirname "$0")/bash-guard.sh"

set -euo pipefail

sudo apt-get -o Acquire::Retries=5 update
sudo apt-get -o Acquire::Retries=5 install -y \
  build-essential \
  clang \
  libclang-dev \
  cmake \
  ninja-build \
  pkg-config \
  libasound2-dev \
  libudev-dev \
  libpulse-dev \
  libpipewire-0.3-dev \
  libssl-dev \
  libfontconfig1-dev \
  libfreetype6-dev \
  libxkbcommon-dev \
  libxkbcommon-x11-dev \
  libwayland-dev \
  libx11-dev \
  libxcb1-dev \
  libgtk-3-dev \
  libgtk-4-dev \
  libgraphene-1.0-dev \
  libayatana-appindicator3-dev \
  libxdo-dev \
  patchelf \
  xdg-utils \
  file \
  wget \
  curl \
  jq \
  libcurl4-openssl-dev \
  unzip
