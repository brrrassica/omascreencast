#!/bin/sh
# Resolve the GameStream host binary and run it.
#
# A copy shipped beside the plugin (bin/omascreencastd) wins; otherwise the
# binary from PATH is used, which is where a distro package installs it.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -x "$here/../bin/omascreencastd" ]; then
  exec "$here/../bin/omascreencastd" "$@"
fi
exec omascreencastd "$@"
