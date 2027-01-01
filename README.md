# TypeScript

Write game classes in TypeScript. They load, run and hot-reload like Blueprint classes.

## Getting started

1. Make a folder `src/classes/<Name>/` in your project with a file `class.ts` that holds a class of the same name.
2. Place the class in a level and press **Play**.

The [TypeScript guide](https://github.com/Far-Beyond-Pulsar/docs/blob/main/public/docs/guides/game-dev/typescript-scripts.md) has examples.

## What you need

Pulsar. The plugin comes with the engine and is on by default, so there is nothing to install. A project can turn it off in its `Pulsar.toml`:

```toml
[plugins]
"pulsar.typescript" = false
```

- Nothing more to run scripts: there is no JavaScript runtime.
- For completion in the code editor, Node.js and typescript-language-server. The editor can install the server for you when you ask.

## What it does

A class is a folder `src/classes/<Class>/` holding `class.ts`. The plugin
compiles it to the same script module a Blueprint class produces, so the engine
loads, runs and hot-reloads both in the same way. There is no JavaScript
runtime: the language is a subset of TypeScript, checked against the engine's
native registry. Classes have arrays, maps and tuples, and import
functions, constants and types from other `.ts` files under `src/`. Generics,
closures and object literals are not supported.

- **Types.** `Pulsar/types/pulsar.d.ts` is written into the project from the
  same registry the compiler checks against.
- **Language server.** The plugin starts typescript-language-server for the
  code editor. It looks at the person's setting, the project's `node_modules`,
  then `PATH`, and otherwise offers a managed install with pinned versions. It
  never installs without being asked.
- **Compiler diagnostics.** The compiler also checks unsaved text, since the
  server accepts TypeScript that the subset rejects. The plugin's
  `compiler_diagnostics` setting turns this off.
- **Field identity.** `class.schema.json` is written next to the source and
  keeps each field's identity across edits. Commit it.

It is an editor tool (`editor_only`): a game runs the compiled modules and
never links it. Editing code is the code editor's job.

## For developers

`pulsar.typescript` ("TypeScript") is a plugin of
[Pulsar-Native](https://github.com/Far-Beyond-Pulsar/Pulsar-Native), which
vendors this repository as a git submodule at `plugins/vendor/typescript`. A
project turns it on or off in its `Pulsar.toml` (`[plugins]`).

### Layout

| Path | What |
|---|---|
| `src/` | The language registration, project compilation, the language server and its managed install |
| `compiler/` | `pulsar_script_ts`: the parser, type checks and lowering to script modules |
| `tests/`, `compiler/tests/` | The server over a scripted pipe, golden modules, and parity with Blueprints |
| `examples_assets/examples/` | Example classes, shown read-only in the editor |

`ICON-NOTICE.md` has the notice for the plugin's icon.

### Building and testing

This plugin's crates are members of Pulsar-Native's workspace (their
dependencies are `workspace = true`), so it builds only inside a Pulsar-Native
checkout:

```bash
git clone --recursive https://github.com/Far-Beyond-Pulsar/Pulsar-Native
cd Pulsar-Native
cargo check -p plugin_typescript -p pulsar_script_ts --tests
cargo test -p plugin_typescript -p pulsar_script_ts
```

A change that spans this plugin and Pulsar-Native merges dependency-first:
merge here, re-pin `plugins/vendor/typescript` in Pulsar-Native to this
repository's `main`, then merge the Pulsar-Native PR (Pulsar-Native's
`.agents/CRATES.md`, "Submodule pins").
