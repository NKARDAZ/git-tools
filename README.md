
<p align="center">
<a href="apps/git-tools"><img src="https://raw.githubusercontent.com/NKARDAZ/Graphics/refs/heads/shared/export/projects/git-tools/social-preview.svg" width="350"></a><br/>
<a href="apps/git-inter"><img src="https://raw.githubusercontent.com/NKARDAZ/Graphics/refs/heads/shared/export/projects/git-inter/social-preview.svg" width="350"></a>
<a href="apps/git-trans"><img src="https://raw.githubusercontent.com/NKARDAZ/Graphics/refs/heads/shared/export/projects/git-trans/social-preview.svg" width="350"></a>
</p>

# Git Tools

A Cargo workspace for independent Git subcommands and supporting libraries.
Each application lives in its own `apps/<tool-name>` directory; shared Rust
crates live under `crates/`.

## Applications

- [Git Inter](apps/git-inter) — selectively synchronize files and directories
  from other repositories without adding a full clone, submodule, or subtree.

## Workspace

The root `Cargo.toml` automatically includes applications from `apps/*` and the
existing `crates/core` library. Build or test the whole workspace from the
repository root:

```shell
cargo build --workspace
cargo test --workspace
```

To work on one application, use its package name, for example:

```shell
cargo build -p git-inter-cli
cargo install --path apps/git-inter
```

See the [Git Inter documentation](apps/git-inter/README.md) for installation,
configuration, synchronization, repository tree inspection, and fast artifact
inspection.

## Disclaimer & Trademarks

```text
DISCLAIMER & TRADEMARK NOTICE
 
This software and its associated subcommands/tools are independent third-party
open-source projects designed to interoperate with Git. They are NOT official
components of the Git project and are NOT affiliated with, endorsed by, sponsored
by, or maintained by the Git project or Software Freedom Conservancy, Inc.
 
Git and the Git logo are either registered trademarks or trademarks of Software
Freedom Conservancy, Inc., corporate home of the Git Project, in the United States
and/or other countries.
 
The icons and visual assets used across these tools are original artworks inspired
by general graph and branching concepts and are not official Git marks.
```
