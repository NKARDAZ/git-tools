# Inter

Inter is a Git subcommand for selectively synchronizing files and directories
from other repositories into a project. It provides file-level vendoring
without adding a full clone, submodule, or subtree to the project.

A source identifies a repository and revision. An artifact maps a file or
directory from that source to a local path. Inter records synchronized commits
in a lock file so that updates are reproducible and upstream changes can be
compared with the local state.

```mermaid
flowchart LR
    Config[".gitinter<br/>sources and artifacts"] --> Resolve["Resolve source revision"]
    Lock[".gitinter.lock<br/>synchronized bases"] --> Compare["Compare upstream, base and local state"]
    Resolve --> Compare
    Compare --> Plan["Plan file changes"]
    Plan --> Apply["Apply changes atomically"]
    Apply --> Project["Project files"]
    Apply --> Lock
```

## Features

- Import individual files, directories, or complete repository trees.
- Follow a branch or tag, use the remote `HEAD`, or pin an exact commit.
- Synchronize multiple repositories through one configuration.
- Update changed files and remove files deleted upstream.
- Detect local modifications before overwriting them, including file type and
  executable-mode changes.
- Account for Git clean filters, line endings, and working-tree encodings when
  comparing files.
- Roll back failed synchronization and recover interrupted operations on the
  next run.
- Preview changes without modifying the project.
- Reproduce a previous synchronization with `--locked`.
- Fetch only the required commits and file contents, without a full clone.
- Preserve symbolic links where the platform supports them.

## Requirements

- Rust 1.100.1 or newer to build from source.
- Git available on `PATH` at runtime.

## Build and install

Build the executable from the repository root:

```shell
cargo build --release
```

The resulting executable is `target/release/git-inter` on Unix-like systems
and `target\release\git-inter.exe` on Windows.

To install it with Cargo:

```shell
cargo install --path apps/git-inter
```

When `git-inter` is on `PATH`, Git exposes it as `git inter`. The executable
can also be invoked directly as `git-inter`.

## Quick start

Register a source that follows the `main` branch:

```shell
git inter source core https://github.com/<User>/<Repository> main
```

Map a file from that source into the current project:

```shell
git inter artifact core README.md vendor/core/README.md
```

Synchronize the configured artifacts:

```shell
git inter sync
```

The `source` and `artifact` commands edit `.gitinter`; `sync` records the
synchronized commits in `.gitinter.lock`. Both files are intended to be
committed to the project’s repository. The `.git-inter` directory and the
default `.git-inter/cache` directory contain local working state; Inter creates
a `.gitignore` containing `*` in each of them. On Unix, journal files and
directory updates are flushed before activation and completion; other platforms
rely on filesystem rename and flush semantics.

```mermaid
sequenceDiagram
    participant User
    participant Inter as git-inter
    participant Remote as Source repository
    participant Cache as Blobless cache
    participant Project

    User->>Inter: source + artifact + sync
    Inter->>Remote: Resolve branch, tag, HEAD or pinned commit
    Inter->>Cache: Fetch commit and trees with blob:none
    Inter->>Cache: List only artifact paths
    Inter->>Project: Compare base and local files
    Inter->>Cache: Fetch only blobs that must be written
    Inter->>Project: Apply changes and update .gitinter.lock
```

## Sources

A source has a project-local name, a repository URL or local path, and an
optional revision:

```shell
git inter source <name> <repository> [branch] [commit]
```

Examples:

```shell
# Follow a branch.
git inter source core https://github.com/Lampadion/Core main

# Follow the remote HEAD by omitting the branch and commit.
git inter source assets https://github.com/example/assets

# Pin an exact commit. The branch is optional positional context in this form.
git inter source docs https://github.com/example/docs main \
  47ed5c41d4c0956293c3c6b7091f5ff0b96f996e
```

A full SHA-1 or SHA-256 commit ID takes precedence over the branch. A pinned
source does not follow newer branch commits.

Remove a source and all artifacts that reference it:

```shell
git inter source core --remove
```

This also removes the source’s lock entry. Files already synchronized into the
project are left untouched.

## Artifacts

An artifact references an existing source and maps a repository path to a
project path:

```shell
git inter artifact <source-name> <source-path> <target-path> [--mixed]
```

Examples:

```shell
# Import one file to an exact local file path.
git inter artifact core README.md vendor/core/README.md

# Import a directory into a local directory.
git inter artifact core assets/icons assets/icons

# Import the whole repository tree; an empty source path selects its root.
git inter artifact core "" vendor/core
```

The source must be registered before adding its artifacts. Target paths must
stay inside the project and must not overlap other artifact targets.

Create one artifact with several source paths by using `-m`. The last path is
their common target:

```shell
git inter artifact core -m instructions/rust/* instructions/global.md LICENSE \
  .github/* --mixed
```

Add a source path to an existing artifact immediately after another source
path, which acts as an anchor:

```shell
git inter artifact core --add-source instructions/licensing.md instructions/global.md
```

If the anchor source path occurs more than once for the named source, append
the existing artifact's target path to select it:

```shell
git inter artifact core --add-source instructions/licensing.md instructions/global.md \
  .github/*
```

The new source uses the target and other settings of the selected artifact.
The operation validates the resulting configuration before changing the file.

Remove an artifact by repeating its source name and both paths:

```shell
git inter artifact core README.md vendor/core/README.md --remove
```

Removal requires an exact match after path normalization and wildcard
expansion; from a section with several sources only the matching `source`
line is removed. It does not remove
the source or files already present in the project, but it forgets the
artifact's base in the lock file, so adding it again starts clean.

## Wildcards, several sources and shared targets

A trailing `*` is the only wildcard. In `source`, `dir/*` selects everything
inside `dir`; in `target`, `dir/*` places the source inside `dir` under its own
name:

| `source`    | `target`        | Result                              |
| ----------- | --------------- | ----------------------------------- |
| `a/b.md`    | `out/c.md`      | `out/c.md`                          |
| `a/b.md`    | `out/*`         | `out/b.md`                          |
| `a/dir`     | `out/*`         | `out/dir/…`                         |
| `a/dir/*`   | `out` or `out/*` | `out/…` (the contents of `dir`)    |

`source` may be repeated in one `[artifact]` section to copy several elements
to the same place. Then `target` has to end in `*`, unless every source ends in
`*` as well:

```ini
[artifact "ai"]
  source = "instructions/rust/*"
  source = "instructions/global.instructions.md"
  source = "instructions/licensing-and-compliance.instructions.md"
  target = ".github/instructions/*"
  mode = mixed
```

Targets of different artifacts must not overlap. An artifact with
`mode = mixed` may share its target directory with other `mixed` artifacts;
they only must not put two things at the same path, which is checked before
anything is written. Every mapping keeps its own base, so a mixed artifact
never deletes files that belong to another one or that you added yourself.
`git inter artifact <source> <path> <target> --mixed` writes such a section.

## Repository tree inspection

Inspect the complete file tree of a configured source without downloading file
contents. Inter resolves the source's pinned commit, branch or tag, or remote
`HEAD`, using the same shallow `blob:none` cache as synchronization:

```shell
git inter tree graphics --json
```

Without `--json` the command prints one `<mode><TAB><path>` line per entry to
standard output (the resolved commit goes to standard error), so the listing can
be piped. Names that cannot be written to a project (control characters, for
example) are still listed; names that are not valid UTF-8 cannot be shown and
are skipped with a warning.

The JSON document contains `schema_version`, `source`, the resolved `commit`,
`entry_count`, and a flat `entries` array in Git tree order. Each entry has a
repository-relative `path`, `kind` (`directory`, `file`, `symlink`, or
`submodule`), six-digit Git `mode`, and object `id`. Directories are included,
so consumers can construct either a hierarchical tree or a flat path picker.
Symbolic links and submodules are reported as entries; their targets and
contents are not read.

```json
{
  "schema_version": 1,
  "source": "graphics",
  "commit": "47ed5c41d4c0956293c3c6b7091f5ff0b96f996e",
  "entries": [
    {
      "path": "design",
      "kind": "directory",
      "mode": "040000",
      "id": "8f4ed03432f30c504d9b95d7a57ba8aeb7861076"
    },
    {
      "path": "design/logo.svg",
      "kind": "file",
      "mode": "100644",
      "id": "950ddbbd87f70356e400dbd9eb234b9447dfccab"
    }
  ],
  "entry_count": 2
}
```

Without `--json`, the command prints the resolved commit and tab-separated
mode/path lines. Use `--locked` to inspect the source commit recorded in the
lock file instead of resolving its configured revision. `--cache-dir` overrides
the configured cache location. Tree inspection does not change project files
or the lock file, but it may create or update the repository cache.

## Fast artifact inspection

Check whether upstream files have changed without running synchronization or
analyzing local project files:

```shell
# Inspect every artifact of a source.
git inter inspect graphics

# Inspect one source path.
git inter inspect graphics -s design/icons

# Inspect every artifact mapping to this target path.
git inter inspect graphics -t assets/icons

# Machine-readable output for editor integrations and other automation.
git inter inspect graphics --json
```

`-s` and `-t` use normalized repository and project paths and may be combined.
Wildcard forms from the configuration are accepted: `-s assets/*` selects the
contents mapping, while `-t vendor/docs/*` selects every source entry mapped
directly into that target directory. The JSON report includes the resolved and
locked source commits, each selected
artifact's source/target paths and configuration line, its base commit, status,
and changed paths. Statuses are:

| Status | Meaning |
| --- | --- |
| `unsynchronized` | The artifact has no base in the lock file. |
| `up-to-date` | Its base is the resolved source commit. |
| `unchanged` | The source commit advanced, but this artifact's subtree did not. |
| `outdated` | Files or modes in this artifact's subtree changed upstream. |
| `base-unavailable` | Its old base commit could not be loaded for comparison. |

Changed paths include their Git status, old/new modes, and old/new object IDs.
This is an **upstream-only** check: it does not report local modifications or
conflict-policy decisions; use `sync --dry-run` when that full analysis is
needed.

```mermaid
flowchart TD
    Start["inspect source"] --> Revision{"Pinned commit?"}
    Revision -->|Yes| Resolved["Use configured commit"]
    Revision -->|No| Remote["One git ls-remote"]
    Remote --> Resolved
    Resolved --> Base{"Artifact base equals resolved commit?"}
    Base -->|Yes| Current["up-to-date<br/>no cache or local-file reads"]
    Base -->|No base| New["unsynchronized"]
    Base -->|Different| Diff["diff-tree on selected paths<br/>tree metadata only, no blobs"]
    Diff --> Status["unchanged or outdated"]
```

For a moving branch, tag, or `HEAD`, an unchanged revision costs one
`ls-remote`; no cache repository is opened. A pinned commit needs no remote
query. Only changed revisions open the shared blobless cache and compare tree
metadata. File contents are never downloaded. Inspection does not modify
project files, the configuration, or the lock file. `--cache-dir` overrides the
configured cache location.

## Synchronization

Synchronize every configured source:

```shell
git inter sync
```

Synchronize only selected sources:

```shell
git inter sync core assets
```

For an unpinned source, Inter resolves its configured branch or tag, or the
remote `HEAD` when neither is specified. It then updates the local artifacts
and writes the resolved commit to the lock file. A pinned source always uses
its configured commit.

Preview the plan without writing project files or changing the lock file.
Resolving revisions may still create or update the local cache. A dry run never
recovers an interrupted earlier run; it asks you to run `sync` once instead:

```shell
git inter sync --dry-run
```

Use only commits already recorded in the lock file:

```shell
git inter sync --locked
```

Every selected source must already have a lock entry. After adding a source,
run `git inter sync <source-name>` once before using `--locked` for it. This
mode does not resolve branches, but it may still fetch a missing locked commit
or blob; it is not an offline-only mode.

## Conflict policies

Inter compares the upstream state, the previously synchronized state, and the
local files. The default `reject` policy prevents local modifications from
being overwritten silently.

| Policy | Behavior when a local file has been modified |
| --- | --- |
| `reject` | Abort before writing anything and report the conflicts. |
| `preserve` | Keep the local file and continue with other changes. |
| `overwrite` | Replace the local file with the upstream version. |

Override the configured policy for one run:

```shell
git inter sync --on-conflict preserve
```

The policy can also be set globally or for an individual artifact in the
configuration file.

## Recovery and content semantics

See also the [detailed English](../../docs/synchronization.en-US.md) and
[Russian](../../docs/synchronization.ru-RU.md) documentation.

Both backends write upstream blob contents without applying smudge filters or
line-ending conversion. A local file counts as unchanged when either its raw
bytes or its content after Git's clean filters equal the expected blob, so blobs
that the project's attributes would normalize (for example CRLF with `eol=lf`)
are never reported as local modifications. The sparse backend uses a scratch
checkout for path selection but reads the original blobs for output. When
comparing a local regular file, it uses `git hash-object --path` with the
project's Git attributes, so clean filters, CRLF/LF conversion, and
`working-tree-encoding` do not create false local modifications. For sources in
the SHA-256 object format the hash is computed through the cache repository of
the source with the project as its work tree, because Git cannot hash in another
object format inside an existing repository. If Git cannot apply these filters,
Inter logs a warning and falls back to comparing raw content. Attributes come
from the project's current working tree and index, not from the upstream commit.

Before applying changes, Inter saves affected files, directory trees, and the
lock file in `.git-inter/journal.preparing`, then activates the journal as
`.git-inter/journal.active`. An ordinary failure rolls the operation back.
Recovery keeps the saved copies until the complete state has been restored, so
an interrupted recovery can be repeated safely. It removes only directories that
the interrupted run created. After an abrupt process termination, the next
`sync` restores the saved state before reading the lock file. A second Inter
process in the same project is refused while one is running
(`.git-inter/run.lock`; delete it only if no such process exists). Editing
commands (`source`, `artifact`) take the same lock, recover an interrupted run
first, and change the configuration and the lock file as one unit. Do not delete
an active journal before recovery.

The lock file records both the resolved source commit and a separate base commit
for every exact `source + remote + target` artifact mapping. Adding or changing
an artifact therefore starts with no previous base instead of inheriting another
artifact's history. If the `preserve` policy kept local changes, those paths are
listed in the lock file (`hold_root`, `hold`) together with the base they really
belong to, while everything else advances to the new commit. Older lock files
remain readable and gain artifact entries on their next successful
synchronization. If the base commit of an artifact can no longer be fetched, the
run fails and names the lock section to delete.

Inter always rejects `..`, `.git` aliases (including `git~1`, trailing dots or
spaces and Unicode characters that HFS+ ignores), control characters and
backslashes in repository paths. Names that only Windows cannot represent
(reserved device names, alternate data streams, trailing dots or spaces) are
rejected when Inter runs on Windows. Artifact targets cannot use the internal
`.git-inter` or `.git` directories. Artifact target overlap checks are
case-insensitive. Symbolic links above the project directory are resolved once
at start. Inter rejects symbolic links and Windows junctions inside the project
(in parent directories of project files, caches, locks, and journals) instead of
writing or deleting through them; it never replaces a link to a directory
automatically. A symbolic link at a file destination is replaced without
modifying its target. Executable bits are preserved on Unix and ignored for
local comparisons on Windows. Windows symbolic links are created when permitted;
if the platform or privileges do not allow them, links are written as regular
files containing the target text, matching Git's `core.symlinks=false` behavior.
Non-UTF-8 repository paths and submodule entries are rejected rather than
silently omitted: a submodule in a selected tree stops the run before anything
is written. Paths read from the lock file and from a recovery journal are
validated like paths from the configuration, and a tampered journal is refused.

## Configuration

The default configuration file is `.gitinter`. Its directory is treated as the
project root. The syntax follows Git’s configuration style:

```ini
[settings]
  on_conflict = reject
  backend = objects
  cache_dir = .git-inter/cache

[source "core"]
  repository = "https://github.com/example/core"
  branch = "main"

[source "docs"]
  repository = "https://github.com/example/docs"
  commit = "47ed5c41d4c0956293c3c6b7091f5ff0b96f996e"

[artifact "core"]
  source = "assets/icons"
  target = "assets/icons"
  on_conflict = preserve

[artifact "docs"]
  source = "README.md"
  target = "vendor/docs/README.md"
```

The `[settings]` section is optional:

- `on_conflict`: `reject`, `preserve`, or `overwrite`; defaults to `reject`.
- `backend`: `objects` or `sparse-checkout`; defaults to `objects`.
- `cache_dir`: repository cache location; defaults to `.git-inter/cache`.

In an `[artifact]` section, the subsection is the source name, `source` is the
path inside that repository, and `target` is the destination in the project.
An empty `source` selects the complete repository tree. `on_conflict` is an
optional per-artifact override.

Use another configuration or lock location when needed:

```shell
git inter --config path/to/config --lock path/to/config.lock sync
```

Global options may precede or follow the subcommand. Add `--verbose` for debug
output.

## Content backends

The default `objects` backend lists selected paths and downloads the required
Git blobs in batches. The alternative `sparse-checkout` backend materializes
selected paths in a temporary work tree and reads their original blobs into the
project. It passes one pattern per file to Git, which gets slow for very large
selections; prefer `objects` for those.

Select a backend for one run:

```shell
git inter sync --backend sparse-checkout
```

Override the cache directory for one run:

```shell
git inter sync --cache-dir .cache/inter
```

## Command reference

```text
git inter source <name> <repository> [branch] [commit]
git inter source <name> --remove
git inter artifact <source-name> <source-path> <target-path>
git inter artifact <source-name> -m <source-path>... <target-path> [--mixed]
git inter artifact <source-name> --add-source <new-source-path> <anchor-source-path> [anchor-target-path]
git inter artifact <source-name> <source-path> <target-path> --remove
git inter tree <source-name> [--json] [--locked] [--cache-dir <path>]
git inter inspect <source-name> [-s <source-path>] [-t <target-path>]
                  [--json] [--cache-dir <path>]
git inter sync [sources...] [--locked] [--dry-run]
               [--on-conflict <policy>] [--backend <backend>]
               [--cache-dir <path>]
```

## Development

Run the test suite and strict lint checks:

```shell
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

## License

Inter is available under the MPL-2.0 License.
