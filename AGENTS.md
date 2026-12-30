# Anubis

Anubis is a Rust workspace. Papyrus files named `ANUBIS` describe targets,
modes and toolchains. Natron installs the pinned tools in `natron.toml`.
Read the relevant sections of [the development guide](docs/development.md)
before editing a subsystem. See [Papyrus](docs/papyrus.md) for the language.
Use the checked-out branch's rules and examples when branches differ.

## Ownership and approval

- **Never merge anything without Forrest's explicit approval in the conversation
  for the specific PRs or branches.** This applies to local merges, GitHub,
  auto-merge and queues. Never bypass review by pushing directly to master.
  Approval to plan, implement, rebase or open a PR and passing CI grant no
  merge permission. Check the reviewed head and base again before landing.
- Keep unrelated changes on separate branches and PRs. Check status first,
  preserve existing work, and ask before rewriting a published branch.
- **Use subagents automatically whenever useful.** Delegate independent
  investigations, disjoint implementation work and independent reviews of
  risky changes without waiting for a separate request. Keep small tasks local.
  Give each agent its scope, base, expected checks and the same approval limits.
  Only the lead coordinates GitHub changes and any approved merge.
- Assign one writer per file. For parallel branches use separate worktrees
  and build directories. The lead reviews diffs, verifies the integrated result
  and reports evidence, remaining risks and decisions for Forrest.
- Use [issue-workflow](.agents/skills/issue-workflow/SKILL.md) for triage,
  plans, board labels and PRs. Link issues and PRs in reports. Start PRs with
  the [triage table](.github/pull_request_template.md). Flag changes to syntax,
  defaults, behavior, CLI or toolchain installs for explicit design approval.

## Engineering constraints

- Support Linux and Windows hosts and targets. Preserve macOS and WebAssembly
  support. Keep host and target choices separate. Use pinned tools and explicit
  environments. Avoid inferring build inputs by parsing C/C++ source or headers.
- A warm build must run no tools or actions, hash no files and rewrite no
  outputs. Preserve the documented GC stamp exception. Cache each action,
  key all inputs, invalidate digests after writes, and stage only files
  reported by dependencies. Never infer outputs by scanning a directory.
- Preserve Papyrus list order, normalized paths, declared headers and
  relocatable outputs. Add regression tests for fixes.

## Local checks

Run from the repo root. In Windows Git Bash prefix commands containing `//`
with `MSYS_NO_PATHCONV=1`.

```sh
cargo test --release --workspace --locked
cargo run --release -- fmt --check
```

Use [verify-change](.agents/skills/verify-change/SKILL.md) to pick integration
tests before pushing or requesting review. For builds, install the required
tools first with `cargo run --release -- install-toolchains`. Downloads are
large and even `--dry-run` can populate the shared cache. Check CI on the
actual branch head and distinguish passed, skipped, pending and blocked tests.
