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

License
-------

criu-coordinator is licensed under the
[Apache 2.0 license](https://www.apache.org/licenses/LICENSE-2.0).
