# Library and CLI

`aggr-lib` contains configuration, ingestion, append-only Git storage, rendering, and command
workflows. Its Rust import name is `aggr_lib`. The root `aggr` package provides argument parsing,
logging, the Tokio runtime, and dispatch through the library. `aggr-ui-model` holds the shared
Rust/TypeScript page contract. See the [library example](../crates/aggr-lib/README.md).

To embed the engine, check out this repository at a release tag, complete the
[mise source setup](native-toolchain.md#reproduce-the-development-environment), and add a path
dependency on `crates/aggr-lib` in that checkout. Cargo builds the reader from `web/` using
`aggr-ui-build`. See the [native build prerequisites](interoperability.md#http-extraction-and-native-builds).

Run library unit tests with `mise exec -- cargo test --locked -p aggr-lib <filter>`, CLI integration
tests with `mise exec -- cargo test --locked --test cli`, and all workspace checks with
`mise run check`. For prebuilt CLI binaries, see [installation](hosting.md#installing-the-binary).
