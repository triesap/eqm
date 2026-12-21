# Getting started

## Prerequisites

Build or install the `eqm` binary and work in a Git repository containing the
application targets. The initial qualified EQM host is macOS arm64.
Consumer inspection runs offline with the binary and authored workspace.
The project's own build tools are needed when that project's runners execute.

## Bootstrap

In an empty Git workspace, preview initialization before writing the initial
EQM files.

```text
eqm init --dry-run
eqm init
```

For the sample workflow, copy the contents of `examples/android-ios/` into a
Git repository root, including `.gitignore`. Keep the `eqm.toml`, `eqm.lock`,
and `eqm/` layout. Replace the sample paths, owners, commands, and identities
when adopting the model in a real product.

Inspect the authored example offline.

```text
eqm --offline doctor
eqm --offline validate
eqm --offline --format json obligations
eqm --offline --format json matrix conformance
eqm --offline --format json check
```

`validate` establishes that authored documents form a current, resolved,
internally valid graph. The sample's `check` exits 1 and reports its missing
artifacts and evidence. `obligations` describes the scope before evidence.
`matrix conformance` exits 0 when it produces a report, whose cells carry
the evaluated results. These commands read the workspace and leave generated
state unchanged.

## Model one vertical slice

Choose one user-visible behavior, such as signup identifier entry.

1. Define its shared requirement in a surface contract.
2. Add Android and iOS bindings that map the requirement to implementation
   artifacts and evidence selectors.
3. Add a policy requiring the relevant facet for each target.
4. Add bounded runner definitions for the target-native tests.
5. Validate and inspect derived obligations.
6. Preview the exact selection with `eqm verify --dry-run --target android`.
7. An application integration can supply the exact approval and host execution
   policy. After its approved run, use `eqm check` to inspect the retained
   evidence. The standalone CLI previews verification and rejects execution
   with exit 5 before starting a worker.

Inspect the model throughout:

```text
eqm --offline show surface account.create.signup.identifier
eqm --offline locate account.create.signup.identifier --target android
eqm --offline context account.create.signup.identifier --target android --max-bytes 32768 --max-depth 4
eqm --offline obligations --unit account.create.signup.identifier
eqm --offline matrix conformance --unit account.create.signup.identifier
```

## Selection and releases

Profiles use finite declared dimensions. Select an exact revision and value.

```text
eqm --offline --policy consumer.critical_flow@1 --profile audience.default@1=region:us check
```

Change-impact analysis uses local `git` and `tar` with a full commit from
the same repository. Commit the sample manifests before running this example.
It uses that `HEAD` and selects a path from the Android target.

```sh
eqm --offline --baseline "$(git rev-parse --verify HEAD)" affected \
  --path apps/android/app/src/main/java/com/example/signup/SignupScreen.kt
```

For a release decision, supply the release profile and an existing exact
release record. Replace the path below with the record for the selected build.

```text
eqm --policy consumer.critical_flow@1 --profile audience.default@1=region:us release check \
  --release-record releases/ios.json
```

Release checks also require independent protected graph authority. Without a
configured protected provider, a well-formed invocation returns Unknown (exit 7).
Exact command arguments do not establish trust.

Release results distinguish pass, fail, and unknown. Never coerce unknown into
pass in wrapper automation.
