# Versioned release builds

The release workflow builds the existing default `cp` profile of `offload-mcp`
on GitHub-hosted Linux x86_64 and macOS ARM64 runners. These cover the Linux
deployment and Apple Silicon development hosts. Each native runner exercises the
executable extracted from its archive with the existing domain-pack protocol
checks; compiling alone is not the acceptance check.

The workflow also produces a source archive at the same commit, including
`Cargo.lock`. It does not publish a package to crates.io, change the default
features, deploy a service, or run paid-model benchmarks.

## Outputs

Each platform has three assets:

- `compute-offload-<version>-<target>.tar.gz`: executable, licenses, README,
  requirements ledger, release-scope report, and embedded release manifest.
- `compute-offload-<version>-<target>.manifest.json`: the same manifest outside
  the archive, with the source commit/tree, lockfile digest, target, toolchain,
  feature profile, workflow URL, and executable digest.
- `compute-offload-<version>-<target>.sha256`: checksums for the archive and manifest.

A corresponding `-source.tar.gz` contains the files at the exact source commit
plus its manifest and scope report. It retains the repository's pinned Git
dependencies; it is not a vendored or offline Cargo package.

The archives are unsigned development distributions. The macOS executable is not
a notarized application bundle. Optional `aries`, `relational`, and
`query-rewrite` features, Python semantic workers, and native solver runtimes are
not included in the binary profile. Their requirements remain in the bundled
scope report rather than being marked complete by this release.

## Build without publishing

Pull requests changing the release workflow, packager, or these instructions run
the native build and packaging checks. Once the workflow is on the default
branch, it can also be run from Actions → Versioned release builds, with
`publish_draft` left off.

Branch builds use a version such as `0.1.0-dev.7.g0123456789ab`, tied to the
source SHA. They upload the three artifacts `release-source`,
`release-x86_64-unknown-linux-gnu`, and `release-aarch64-apple-darwin` for 14
days. They do not create releases or tags.

Download a run with:

```sh
gh run download RUN_ID --repo Theoremrs/compute-offload --dir release-downloads
```

GitHub Actions artifact retention is temporary. The tag-triggered draft release
below is the durable distribution path.

## Create a versioned draft

Choose a reviewed source commit and a unique tag. The numeric version must match
`Cargo.toml`; a prerelease suffix is allowed. For example:

```sh
git tag -a v0.1.0-alpha.1 SOURCE_COMMIT -m "Compute Offload v0.1.0-alpha.1"
git push origin v0.1.0-alpha.1
```

A pushed `v*` tag runs the builds. Only after both native smoke checks and the
source job succeed does the publication job create a draft prerelease and attach
all assets. The release is not marked latest and remains unpublished for review.
For a rerun, assets may be replaced only while the existing release is a draft;
published releases are refused.

The workflow uses the existing `scripts/release_scope.py` reporter. It compares
with the nearest ancestor `v*` tag when there is one, and blocks unexplained
scope removal or rewriting. For a first release, it explicitly records that no
prior ledger was compared. Publishing a build does not upgrade ledger evidence
or satisfy the remaining architecture acceptance gates.

Before publishing a draft, inspect its workflow result and bundled scope report,
verify the target and manifest, and check the asset checksums:

```sh
gh release download v0.1.0-alpha.1 --repo Theoremrs/compute-offload --dir release
cd release
shasum -a 256 -c ./*.sha256
```

A manual workflow can attach to an existing version tag by selecting that tag and
enabling `publish_draft`. Publishing from a branch is rejected. The workflow's
build jobs have read-only repository access; only the final draft job has release
write access. No Fly token, deployment secret, or external package credential is
needed.

The Rust library can be consumed from its version tag and pinned source revision.
Use the standalone package's public API; a binary release does not establish the
separate Theorem consumer migration or runtime acceptance gate.
