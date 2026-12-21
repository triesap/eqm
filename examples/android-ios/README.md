# Android and iOS equivalence

This example models one signup requirement across Android/Jetpack Compose and
iOS/SwiftUI targets. The `eqm/` directory contains authored product authority.
`eqm.toml` selects it and declares both application roots. `eqm.lock` is the
sample lockfile and `.gitignore` declares the generated state directory.

Copy this directory's contents, including `.gitignore`, into the root of a Git
repository. Run the read-only example with the `eqm` binary.

```text
eqm --offline doctor
eqm --offline validate
eqm --offline --format json obligations --unit account.create.signup.identifier
eqm --offline --format json matrix conformance --unit account.create.signup.identifier
eqm --offline --format json check --unit account.create.signup.identifier
eqm --offline --format json verify --target android --dry-run
```

Doctor, validation, obligations, and matrix rendering exit 0. Check exits 1
with findings for the fixture's missing artifacts and evidence. The offline
dry run exits 1 and records unresolved native work. The example supplies
illustrative runner paths. The read-only commands
leave `.eqm/` absent in a fresh copy.

For a real workspace, use its own build roots, owners, test selectors, and
runner executables. The runner files illustrate direct Gradle and Xcode
invocations. Preview the plan before providing explicit execution authority
through a configured acquisition host.
