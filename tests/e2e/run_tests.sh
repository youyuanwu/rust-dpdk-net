#!/bin/bash
# Run Ansible E2E tests
# Usage: ./run_tests.sh [playbook] [--local] [extra ansible args]
#        ./run_tests.sh --local playbooks/test_connectivity.yml
#        ./tests/e2e/run_tests.sh [playbook]  (from repo root)

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

# Parse arguments
USE_LOCAL=false
PLAYBOOK=""
EXTRA_ARGS=()

for arg in "$@"; do
    case "$arg" in
        --local|-l)
            USE_LOCAL=true
            ;;
        *)
            if [[ -z "$PLAYBOOK" && "$arg" == *.yml ]]; then
                PLAYBOOK="$arg"
            else
                EXTRA_ARGS+=("$arg")
            fi
            ;;
    esac
done

# Default playbook
PLAYBOOK="${PLAYBOOK:-playbooks/hello_world.yml}"
# If playbook path starts with tests/e2e/, strip it (for running from repo root)
PLAYBOOK="${PLAYBOOK#tests/e2e/}"

# Select inventory
if [[ "$USE_LOCAL" == "true" ]]; then
    if [[ -n "${E2E_INVENTORY:-}" ]]; then
        INVENTORY="$E2E_INVENTORY"
    else
        INVENTORY=$(mktemp --suffix=.json)
        trap 'rm -f -- "$INVENTORY"' EXIT
        python3 "$SCRIPT_DIR/inventory_local.py" --snapshot > "$INVENTORY"
    fi
    echo "=== Running Ansible E2E Tests (LOCAL VMs) ==="
else
    INVENTORY="inventory.py"
    echo "=== Running Ansible E2E Tests (Azure VMs) ==="
fi

if [[ "$USE_LOCAL" != "true" ]]; then
    chmod +x "$INVENTORY"
fi

echo "Playbook: $PLAYBOOK"
echo "Inventory: $INVENTORY"
echo "Extra args: ${EXTRA_ARGS[*]}"
echo ""

# Check inventory
echo "=== Inventory ==="
if [[ "$USE_LOCAL" == "true" ]]; then
    python3 "$SCRIPT_DIR/inventory_local.py" --validate "$INVENTORY"
else
    ./"$INVENTORY" --list | jq -r '.vms.hosts[]' 2>/dev/null || echo "No VMs found"
fi
echo ""

# Run the playbook with any extra arguments
ansible-playbook -i "$INVENTORY" "$PLAYBOOK" -v "${EXTRA_ARGS[@]}"
