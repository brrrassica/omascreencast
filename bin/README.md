# Bundled daemon

`omascreencastd` is the release build of the GameStream host from
`omascreencastd/`. The plugin's `scripts/daemon.sh` prefers this copy and falls
back to `omascreencastd` on `PATH`, so a plain `omarchy plugin add` works with
no extra install step (D11).

It is a build artifact, not source: rebuild it from the workspace with

```sh
cd omascreencastd && cargo build --release -p osc-daemon --bin omascreencastd
install -m755 target/release/omascreencastd ../bin/omascreencastd
```

and commit it together with the source change it corresponds to.
