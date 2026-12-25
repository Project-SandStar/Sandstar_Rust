#!/bin/bash
# deploy-todd.sh - Deploy Rust Sandstar to site A BeagleBone (<device-id>)
#
# This is a convenience wrapper around deploy-baha.sh for the site A device.
# site A is directly reachable (no jump host needed).
#
# Usage:
#   ./deploy-todd.sh
#
# The site A device was the first Rust deployment (Phase 5.9, 2026-03-18).
# Current known IP: <device-ip> (was previously <device-ip>)
# Port: <ssh-port>, User: <user>
#
# Environment variables:
#   SANDSTAR_SUDO_PASS  (required) - sudo password on device
#   SANDSTAR_SSH_KEY     (optional) - SSH key path (default: ~/.ssh/id_ed25519)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

# site A - direct connection, no jump host
export SANDSTAR_SSH_PORT="${SANDSTAR_SSH_PORT:-<ssh-port>}"
export SANDSTAR_USER="${SANDSTAR_USER:-<user>}"

# Unset jump host to ensure direct mode
unset SANDSTAR_JUMP_HOST 2>/dev/null || true

exec "$SCRIPT_DIR/deploy-baha.sh" "${1:-<device-ip>}"
