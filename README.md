CRIU Coordinator
====================

_criu-coordinator_ enables checkpoint coordination among multiple processes, containers, or Kubernetes Pods.

Usage Example
-------------

1. Start coordinator server

```console
criu-coordinator server --address 127.0.0.1 --port 8080
```

2. Create directory for CRIU image files and copy `criu-coordinator.json`

```console
mkdir /tmp/test
cp example-config/criu-coordinator.json /tmp/test/
```

3. Configure CRIU to use criu-coordinator

```console
mkdir -p /etc/criu/
echo action-script="$(which criu-coordinator)" | sudo tee /etc/criu/default.conf
```

A configured action hook and the `client` command exit with an error if the
coordinator fails to acknowledge the request. Set `CRIU_COORDINATOR_TIMEOUT`
to a positive number of seconds to override the default of 120 seconds. The
deadline covers the connection and the initial reply, including time spent
waiting for dependencies. After the initial reply, the streamer captures images
in the background. The same timeout bounds stalled socket reads and writes
during transfer. Unconfigured processes skip coordination.

Concurrent checkpoint attempts
------------------------------

Set `CRIU_COORDINATOR_ATTEMPT_ID` in the environment of each participating
CRIU invocation or `client` command. Use the same value for all members of
one attempt and a new value for the next dump or restore. Two attempts can
then use the same member names without satisfying each other's dependencies.
The coordinator stores streamed images under
`/tmp/server-images/attempts/<attempt>/<member>/`. The attempt and member
names must each be a single filename component.

On the wire, wrap the usual request as follows:

```json
{"version":1,"attempt_id":"capture-a","request":{"id":"leader","action":"pre-dump","dependencies":"follower"}}
```

Use this envelope for every hook and dependency registration in the attempt.
With the environment variable unset, clients use the original request format.

License
-------

criu-coordinator is licensed under the
[Apache 2.0 license](https://www.apache.org/licenses/LICENSE-2.0).
