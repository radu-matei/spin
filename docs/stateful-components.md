# Stateful HTTP components with local SQLite

A stateless HTTP router sends requests to
`https://spin.alt/component/<component-id>/<instance-id>/<path>`. The target
declares `stateful = true` in its component manifest and exports
`spin:stateful-component/lifecycle@0.2.0`. Spin calls `initialize(instance-id)`
once per activation. Requests to that identity share a Wasmtime store and can
interleave at await points. Spin drains handlers and response bodies before
calling `snapshot()`. An idle eviction or process restart discards guest memory.

## Persist data for one instance

Grant the stateful component `sqlite_databases = ["instance-db"]` in its
`spin.toml`. Pass a runtime config to `spin up --runtime-config-file runtime.toml`.

```toml
[sqlite_database.instance-db]
type = "spin"
path = "./instance-data"
```

Use a dedicated directory per deployment. The CLI resolves relative paths from
its working directory. Spin gives each component and instance ID pair a SQLite
file in that directory. The filename is a SHA-256 digest over a version byte and
the two length-prefixed UTF-8 identifiers. The host owns these files. Components
open `instance-db` through Spin's SQLite interface. Committed transactions
survive eviction and process restarts on the same disk. Uncommitted transactions
roll back when the instance is destroyed.

The HTTP process owns the active generation. Route each identity to one owner.
Separate replicas need explicit routing and storage placement. Back up the
SQLite files and budget for their aggregate disk use independently of the limit
on active instances.

## Run the Unkernel example

This branch pins Wasmtime 51.0.0. Setting `SPIN_COMPONENT_MODEL_THREADING=1`
enables cooperative component threads and Wasm exceptions. The Unkernel
launcher sets the variable. From the stateful examples checkout containing
`examples/rust/unkernel`, point its build at this Spin checkout.

```sh
SPIN_SOURCE=/absolute/path/to/spin examples/rust/unkernel/build.sh
python3 scripts/run-example.py unkernel
```

The example's build script composes the kernel adapter, guest façade, router and
browser terminal. See the example README for toolchain prerequisites. Open
`http://127.0.0.1:3035/` for the shell and `http://localhost:3036/` for the
dashboard. Each boot starts with a fresh guest filesystem. A guest application
that needs durable data must explicitly write it to the instance database.

Run `make test-stateful` in Spin for the SQLite and lifecycle acceptance suite.
Run `python3 examples/rust/unkernel/acceptance.py` in the examples repository
after building the sample to exercise Linux boot, PTY I/O and idle reactivation.
