#!/usr/bin/env bash
# Build the present source as version 9.0.0, for the tests of upgrades in run.sh.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
KUBELIK_VERSION=9.0.0 KUBELIK_DIST=$PWD/target/vm/next scripts/build-release.sh amd64
