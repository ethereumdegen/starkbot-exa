# ADR 0001: Model-facing prompts live in RON files, not Rust string constants

Status: accepted (2026-12-05)

## Context

The agent's instructions were Rust string constants and literals: the run
instructions (`INSTRUCTIONS`, `REPOSITORY_INSTRUCTIONS`, plan mode, publication),
the platform and subagent prompts, the compaction request and every tool
description. The largest was a single ~5 KB line. They were hard to read, review and
diff, every wording change touched Rust source, and prose and control flow were mixed
in the same files.

## Decision

Model-facing prose lives in one RON file per crate, next to its `Cargo.toml`:

| File | Holds |
| --- | --- |
| `agent/prompts.ron` | platform prompt, research-subagent prompt, compaction request, `task`/`todo` tool descriptions |
| `backend/prompts.ron` | run instructions and their sections, the run-start/no-Buildr notes, repository-skill notice, `propose_plan`/`skill` tool descriptions |
| `buildr/prompts.ron` | descriptions of the Buildr tools |

- Values are RON raw strings (`r#"…"#`) so prose keeps its real line breaks and needs
  no escaping. Sections that are concatenated into one prompt are separate fields
  without leading newlines; the code joins them.
- Each file is embedded at compile time with `include_str!` and parsed once, on first
  use, into a typed struct (`std::sync::LazyLock`). The struct's fields are required
  and unknown fields are rejected (`#[serde(deny_unknown_fields)]`), so a missing,
  misspelled or stale prompt fails loudly.
- Templated prompts use named placeholders (`{target}`, `{workspace}`) replaced in
  code with `str::replace`; never positional `format!` arguments.
- Tool descriptions are a map keyed by tool name. JSON Schemas of tool parameters stay
  in Rust next to the structs that deserialize those arguments: they are code
  contracts, not prose.
- Every crate has a unit test that parses its file and checks that each tool it
  defines has exactly one description (no missing, no unused entries).

Not prompts, so they stay in code: tool results, error and approval messages built
from runtime values, SQL, shell scripts and protocol identifiers.

RON over JSON: JSON strings cannot span lines, so long prose would again be one
escaped line. RON raw strings read like the prose they are, and RON keeps typed
structs and maps.

## Consequences

- Prompt edits are data diffs in one place per crate; review sees whole paragraphs.
- A malformed or incomplete prompt file fails `cargo test` (and would panic on first
  use), never silently sends an empty prompt.
- New prompt text goes into the crate's `prompts.ron` plus a field on its prompt
  struct; new tools add their description there.
- Adds the `ron` crate as a dependency of `agent`, `backend` and `buildr`.
