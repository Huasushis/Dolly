#!/bin/sh
# Creates the instance on the first start of the container, then runs it.
set -eu
examples=/examples
if [ ! -e /data/instance ]; then
    dolly package install "$examples/packages/meter" "$examples/packages/tally"
    dolly init /data/instance "$examples/templates/two-meters.json"
fi
# Without --until-idle it would run until the container is stopped.
exec dolly run /data/instance --deploy "$examples/deployments/container.json" --until-idle
