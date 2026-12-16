# AGENTS.md — workspace rules

Read this before changing code. This repository is a Rust workspace for a
modular agent harness: a zero-domain micro-kernel, pure port contracts,
independent packages, and one TUI frontend.

## Layout

```
crates/
  contracts/protocol/   pure serializable data shared by runtime and frontends
  contracts/sdk/        port traits only (no implementations, no policy)
  runtime/              zero-domain micro-kernel: Registry, EventBus, JobManager,
                        CommandBus, WidgetBus, DI store, Runtime/RuntimeBuilder
  core/*                foundational sdk packages (independent, no siblings)
  packages/*            optional sdk packages (gateway, runner-react, ...)
  support/*             technical crates (tool-schema): no domain, no workspace deps
  frontends/lrs/        TUI + composition root (LocalBackend, in-process runtime)
```

## Hard rules

1. `contracts/sdk` contains **only** port traits and type aliases. No policy,
   no HTTP, no filesystem, no concrete implementation. `sdk::ports` is the
   module name: never call it `core` again.
2. `crates/runtime` contains **only** orchestration. It depends on `protocol`
   and `sdk`; it must never depend on a package or a frontend.
3. Every package in `crates/core/*` and `crates/packages/*` depends **only** on
   `protocol`, `sdk`, `support/*` and its own technical crates. Never on
   `runtime`, never on a frontend, never on a sibling package (in either
   folder). `support/*` depends on no workspace crate. `lrs` is the composition
   root: the only crate that may depend on packages. A test that needs two
   packages together belongs in `lrs`.
4. A plugin's `manifest()` in code is the single source: its registrations,
   `inject` (service keys it reads with `ctx.get`) and `config_schema`. The
   runtime validates each `ctx.effect()` against the manifest of **that
   plugin**. Lifecycle: an instance is Pending until its injections are
   available, Active once applied, Failed on bad config or apply error. Losing
   or replacing an injected service disposes and re-applies its dependents.
   `Runtime::fork` / `dispose` make more instances of one plugin, each with its
   own config and `Disposer`. `RuntimeBuilder::build` refuses a runtime with an
   instance that is not Active and names it; `build_unchecked` is for hosts
   that complete the graph later.
5. Registrations are RAII effects: `ctx.effect()` returns a `RegistrationHandle`
   whose drop undoes the contribution. Keep the handle in a `Disposer`.
6. Services are typed: a `ServiceKey<T>` in `sdk::service_keys` fixes the type
   stored under its name. Provide with `Service::new(&KEY, value)`, read with
   `ctx.get(&KEY)` / `Registry::get(&KEY)`; no inline names, no downcasts.
7. Model-facing text (tool schemas, prompts, renderings, diagnostics) contains
   only task-relevant concepts. No UI, transport or implementation vocabulary.
   Stable text is pinned by tests.
8. Enforcement happens in the deciding operation (the tool executor), never in
   a wrapper, a listener order trick or a schema filter.
9. No `#[allow(dead_code)]`. Zero warnings is the bar.
10. No `unused` prefixes, no `let _ =`, no placeholder implementations in
    production code. Tests may use mocks only under `#[cfg(test)]`. A dropped
    result is handled and says why (see `app::side::deliver`), not discarded.
11. Enforced by tooling. Rule B (exhaustive matches: no `_` over our enums, so a
    new variant breaks every match) and "no panics in library code" (no
    `unwrap`/`expect`/`panic!` outside tests) are workspace clippy lints, run by
    `cargo clippy --workspace --all-targets -- -D warnings`. Rule A (no struct or
    enum reusing a contract type name outside `contracts/`) is checked by
    `cargo xtask arch`.


The TUI talks to the in-process runtime only, through `Backend`. It never
calls the runtime directly from `App`.

`--executor ptc|native` picks the tool executor of the local backend; the
default is `ptc` (code mode). Tools only touch files inside the directory
`lrs` was started in; `bash` is not confined.

`~/.lele/lrs-store.toml` (secrets and config of the local backend):

## Build and verify

On Windows, TLS depends on `ring` and needs the correct 64-bit mingw-w64 on
`PATH`. Use the wrapper:

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1 build --release
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

`install.ps1` puts `lrs.exe` in `~/.local/bin`. If an old process holds the
file, it warns and copies in place; open a new shell to pick up the new binary.

Verification before handing off:

```sh
cargo check --workspace --all-targets          # default: local-runtime
cargo test --workspace
cargo xtask verify        # dependency edges + contracts.inspect snapshot
```

`contracts.inspect` is the binding contract. Below its marker it is generated
by `cargo xtask inspect` from the public surface of protocol, sdk and runtime,
plus the edge rules of `cargo xtask arch`. `cargo xtask verify` fails on any
difference: a contract change is committed together with its regenerated
`contracts.inspect`, never hand-edited.
