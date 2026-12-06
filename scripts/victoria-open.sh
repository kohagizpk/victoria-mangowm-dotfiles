#!/usr/bin/env bash
# Compatibility entry point kept for personal binds and older menus.
# All actions are implemented by victoria-action.sh.
exec "$(dirname -- "${BASH_SOURCE[0]}")/victoria-action.sh" "${1:-settings}" "${@:2}"
