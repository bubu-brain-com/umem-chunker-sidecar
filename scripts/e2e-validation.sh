#!/usr/bin/env bash
set -eu
: "${KERNEL_BIN:?Set KERNEL_BIN to the test kernel executable}"
exec python3 "$(dirname "$0")/e2e.py"
