# Releasing the `rostra-client` crate closure

Run the durable local release check with:

```console
just check-client-release
```

The check packages these crates in publication order:

```text
rostra-util-error
rostra-util-fmt
rostra-util-dedup-chan
rostra-jpeg-validate
rostra-core
rostra-p2p-api
rostra-djot
rostra-p2p
rostra-dm
rostra-client-db
rostra-client
```

For every crate, it generates the actual `.crate` archive and compares its file
list with the package's curated source, documentation, tests, examples, README,
and license files. The check first snapshots all package inputs, including
untracked or ignored files under `crates`, into an isolated temporary workspace.
This preserves the file-selection behavior of a live publish while preventing
temporary dependency resolution from rewriting the live `Cargo.lock` during
parallel CI jobs. While generating downstream archives, temporary Cargo
configuration patches use already generated internal dependencies because their
versions do not exist in the crates.io index yet. The check then extracts
all eleven archives into a temporary directory and creates an unrelated binary
crate outside the workspace. A narrowly scoped `[patch.crates-io]` table points each Rostra
dependency at one extracted archive. `cargo check` compiles that consumer in a
fresh target directory, and `cargo metadata` confirms that every Rostra package
came from the extracted artifacts rather than a sibling workspace source.

This local patch checks that the artifacts form a compilable `rostra-client`
closure before their versions exist on crates.io; it does not simulate registry
resolution. A separate check compiles the extracted `rostra-p2p` artifact against
the extracted `rostra-core` artifact and patches `rostra-jpeg-validate` to its
extracted artifact, so a synchronized version bump does not depend on those
versions already existing in the registry. The check runs `cargo publish --dry-run`
for the three utility packages, the JPEG validator and `rostra-p2p-api`. None
has unpublished Rostra dependencies at the current version.

The extracted consumer enables `rostra-client-db/native-media-jpeg` and
`rostra-core/avatar-display`. Package the separately named, dependency-free JPEG
validator before core and the database. Core's optional dependency on the
still-unpublished `rostra-jpeg-validate` requires the temporary extracted-artifact
patch during downstream packaging and the standalone p2p check, even with
`avatar-display` disabled: Cargo resolves optional dependencies regardless of
whether the feature is enabled. The validator's curated closure includes both
upstream licenses, provenance, private source and regression fixtures; it does
not claim the project's MPL license for upstream code. This is local validation
only, not authorization to publish. Consumers do not need a workspace-root
decoder override.


## Final registry validation and publication

This workflow produces a crates-only SDK release, not a Rostra application
release. Record user-visible crate changes in the release commit's summary and
details; the project does not maintain a separate crate changelog. Tag the
successfully published release commit as `rostra-client-v<VERSION>`. Do not use
`v<VERSION>`: `v*` is reserved for product releases and triggers the GitHub
binary, DEB, and RPM release workflow when pushed there.

Create and review the release commit before final validation. Check out that
exact commit with a clean working tree, run `just check-client-release` and the
normal CI checks, and make no source changes until all registry uploads finish.
`cargo publish` repackages the live tree, so this rule keeps every uploaded
archive aligned with the reviewed and validated commit. If any source change is
needed, stop publication, amend and re-review the release commit, then restart
validation from the beginning.

Publish one package at a time in the order above. After crates.io exposes each
new package to its index, run the next package's real registry dry-run and then
publish it:

```console
cargo publish --dry-run -p rostra-djot
cargo publish -p rostra-djot

cargo publish --dry-run -p rostra-p2p
cargo publish -p rostra-p2p

cargo publish --dry-run -p rostra-client-db
cargo publish -p rostra-client-db

cargo publish --dry-run -p rostra-client
cargo publish -p rostra-client
```

Run the dry-run and publish steps for all eleven packages listed above.
The final registry dry-runs prove what the local patch cannot: crates.io index
availability and normalized registry dependency resolution for each staged
package. A dry-run never uploads; only the subsequent real publish validates
credentials, package ownership, and the live upload service. This release excludes
`rostra-util`, `rostra-web-ui`, and `axum-dpc-static-assets` because they are
outside the publication closure. After all eleven package versions are available and a
fresh registry-only consumer succeeds, tag the unchanged release commit and
publish that tag through the project's canonical Radicle remote.
