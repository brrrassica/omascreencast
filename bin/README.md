# Bundled daemon

`omascreencastd` is the release build of the GameStream host from
`omascreencastd/`. The plugin's `scripts/daemon.sh` prefers this copy and falls
back to `omascreencastd` on `PATH`. This preference only applies to manual
installs (`omarchy plugin add` and other source checkouts): the Arch package
never ships a daemon inside the plugin payload — it installs
`omascreencastd` at `/usr/bin`, which the `PATH` fallback picks up.

It is a build artifact, not source: rebuild it from the workspace with

```sh
cd omascreencastd && cargo build --release -p osc-daemon --bin omascreencastd
install -m755 target/release/omascreencastd ../bin/omascreencastd
```

and commit it together with the source change it corresponds to.
