# Plugin_TypeScript

`pulsar.typescript`: TypeScript as a scripting language: `class.ts` compiles to engine script modules, plus its language server.
Pulsar-Native vendors this repository at `plugins/vendor/typescript`; it builds only
inside a Pulsar-Native checkout (see `README.md`).

## Required for every agent

This plugin draws nothing itself. Before any change that touches rendering,
load the **`helio-architecture`** skill. Its single source is Helio's
[`.agents/skills/helio-architecture/SKILL.md`](https://github.com/Far-Beyond-Pulsar/Helio/blob/main/.agents/skills/helio-architecture/SKILL.md); in a Pulsar-Native
checkout it is at `crates/renderer/helio/.agents/skills/helio-architecture/SKILL.md`.

Follow the skill's steps in order and end with its report section (Design,
AAA comparison, Deleted, Verified). Anything you brief (a subagent, another
session or another agent) must load the skill too. The skill is the single
source of these rules: this file only points to it, so change the skill
rather than copying rules here.

## Docs

| File | What |
|---|---|
| Pulsar-Native `.agents/SCRIPT_LANGUAGES.md` | The `Language` registration, the script language contract, the module store |
| Pulsar-Native `AGENTS.md`, `.agents/PLUGIN_SYSTEM.md`, `.agents/CRATES.md` | Plugin descriptors, the installed set, submodule pins |

## Key commands (from the Pulsar-Native root)

```
cargo check -p plugin_typescript -p pulsar_script_ts --tests
cargo test -p plugin_typescript -p pulsar_script_ts
cargo test -p installed_plugins  the installed set and absent plugins
```
