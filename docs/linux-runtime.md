# Building for Linux without running Zig

Anubis targets x86-64 Linux with glibc 2.28 as the baseline. You can build
on a newer system, Windows or macOS. The build needs to know which functions
a 2.28 system provides. The destination machine supplies their implementations.

## Follow a call to memcpy

1. **Before the build**, Zig's [ABI tool](https://github.com/ziglang/glibc-abi-tool/blob/master/glibc/README.md)
   collects glibc symbol lists. The pinned Zig source archive contains a compact
   index at `lib/libc/glibc/abilists`. It describes names, libraries, architectures
   and symbol versions. It contains no implementation of `memcpy`.
2. **At compile time**, Clang uses the Linux and glibc headers from that archive.
   The toolchain defines `__GLIBC_MINOR__=28` so declarations match the link target.
3. **At link time**, the [Anubis glibc rule](../src/rules/glibc_rules.rs)
   does work previously handled by [Zig](https://github.com/ziglang/zig/blob/0.15.2/src/libs/glibc.zig).
   It reads the index, selects versions for this target and uses LLVM to make
   temporary shared libraries. For an external call to `memcpy`, the libc stub
   gives the linker the default x86-64 version `GLIBC_2.14`. A function first
   available in 2.36, such as `arc4random`, is unavailable for a 2.28 link.
4. **At run time**, the Linux loader resolves that versioned reference to the
   machine's real libc. Never ship the stubs. Even the static C++ runtime modes
   still use the system glibc. Check prebuilt dependencies separately because
   each can bring its own minimum glibc requirement.

## Which parts contain real code?

- **Startup and compatibility.** Anubis compiles startup objects and
  `libc_nonshared.a` from sources in Zig's distribution. For example, on 2.28
  the [stat wrapper](https://github.com/ziglang/zig/blob/0.15.2/lib/libc/glibc/io/stat-2.32.c)
  calls the older `__xstat` entry point. The ABI index alone cannot do that.
  There is no general fallback for a newer API.
- **Compiler helpers.** LLVM compiler-rt supplies operations such as 128-bit
  division. The project supplies a few missing conversions. Choosing these
  objects carefully keeps calls like `sqrt` and `log` bound to system libm
  ([#337](https://github.com/forrestthewoods/anubis/issues/337)).
- **C++ runtime.** The [toolchain targets](../toolchains/ANUBIS) build libc++,
  libc++abi and libunwind from the Zig distribution. The mode chooses shared
  or static C++ libraries.

## Toolchain definition

The Linux toolchain adds `//toolchains:glibc` through `exe_deps`. Application
targets do not need to name it. The expanded rule looks like this.

```papyrus
glibc(
    name = "glibc",
    glibc_dir = RelPath("zig/lib/libc"),
    target_triple = "x86_64-linux-gnu",
    glibc_version = "2.28",
)
```

## Updating and verifying

[Natron's manifest](../natron.toml) now pins one host-independent Zig 0.15.2
source archive. The existing installer still caches the full extracted tree.
This removes the host compiler requirement without promising a smaller cache.
The separate `compiler_rt_src` entry extracts compiler-rt from an LLVM source
archive. Keep that release aligned with Clang. Old cache entries may remain.

After switching branches, run `anubis install-toolchains`. To refresh just
these inputs in an otherwise complete installation use
`anubis install-toolchains --only zig --only compiler_rt_src`. Projects with
their own manifests and `zig_glibc` rules need matching updates to both files.

When changing Zig, check the binary index format, source paths and wrapper
cutoffs. When changing the baseline, update headers and the rule together.
Review `GENERATOR_VERSION` when changing generated output. On Linux run
`cargo test --release --test linux_runtime -- --ignored` with toolchains
installed. It inspects ELF imports and exports and runs both C++ runtime modes.
Also exercise deployed programs on the oldest supported system.

## Checking SuperDex

The [SuperDex fork](https://github.com/forrestthewoods/superdex/tree/anubis)
keeps the Anubis port on `anubis`, based on the upstream default branch
[`stable`](https://github.com/facebookresearch/project_superdex/tree/stable).
The [manual SuperDex workflow](../.github/workflows/superdex.yml) pins a
commit on the fork. Update its `superdex_ref` default after validating a
new port. An override can name a branch, which the workflow resolves once
so every builder and test runner uses the same checkout.

Choose the Anubis branch to test under **Actions → SuperDex → Run workflow**.
For the CLI, specify both inputs explicitly when testing a PR with a new pin.

```sh
gh workflow run superdex.yml --ref "$ANUBIS_BRANCH" -f superdex_ref="$SUPERDEX_SHA" -f wheels=all
```

- `core` builds Physics and Robotics for both targets on both hosts.
- `all` builds ten wheels per host and target, checks FP64 imports, Lab,
  Recorder and packaged executables, and runs 14 native suites per host.
  Allow several hours. Native reports include the GoogleTest XML and logs.
- Both choices install each artifact set separately in Python 3.12, check
  dependencies and run the rigid-body and robot-loading examples. Missing
  host artifacts fail their installation jobs.
