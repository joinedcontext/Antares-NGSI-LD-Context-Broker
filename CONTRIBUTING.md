# Contributing

Antares is developed in the open under EUPL-1.2. This file is the whole
process: where a commit goes, what has to be green before it moves, and
how a release is cut.

## Branches

| Ref | Holds | How it moves | Gate |
|---|---|---|---|
| `dev` | the next release; the default branch | maintainers push commits, everyone else opens a pull request into it | `ci`: workspace tests, then the quick ETSI matrix (file, postgres, timescale) |
| `v*` tag | one release, on the `dev` commit it tested | the release run of `full` creates it once its whole grid is green | `full`: workspace tests, all seven ETSI cells, both wasm tiers, upgrade path, release binaries |
| `main` | the latest release | the same release run merges the released commit into it | none of its own: it only ever receives a released commit |

GitHub rulesets (`dev/branch-protection.sh` applies them) and one job
of `full` (`dev/check-source.sh`) enforce the table:

- `dev` rejects force pushes and deletion. History there is linear: a
  pull request lands by rebase or squash, never as a merge commit.
- A release runs on `dev`, its version equals the `Cargo.toml`
  workspace version, and its tag does not exist yet, or the run stops
  before the grid starts.
- A release tag is created only after the whole grid is green, then is
  never moved and never deleted.
- `main` rejects force pushes and deletion. The release run moves it;
  nobody pushes to it by hand.

`dev` is the default branch on purpose. A new pull request targets it
without anyone choosing, and the scheduled workflows (`full` twice a
week, `strict`, `fuzz`, `roll-weekly`, `scale-weekly`) run on the
default branch, where the new code is. The `:dev` image and the public
ETSI badges describe `dev`; `:latest`, the versioned images and `main`
describe the latest release.

## The path of a change

**From a fork (everyone without write access).**

1. Fork, then branch from `dev`: `git switch -c 5.6.6-delete-entity origin/dev`.
2. Commit under the rules below: one change per commit, signed off.
3. Open the pull request into `dev`. `ci` runs on it; a first-time
   contributor's run waits for a maintainer to approve it.
4. Keep the branch current with `git rebase origin/dev`, not by merging
   `dev` into it.
5. A maintainer lands it by rebase when every commit stands on its own,
   by squash when the branch is one change told in several commits.

What a pull request from a fork can and cannot do here:

- Its run waits for a maintainer's approval, every time, and the
  maintainer reads the diff of `.github/` and `dev/` before approving,
  because the run executes the pull request's code.
- It gets a read-only token and no secrets. No workflow uses
  `pull_request_target`, and the jobs that publish an image, a release
  or the Pages site run on this repository's branches and tags only.
- It reads the build caches and never writes one, so it starts warm and
  leaves nothing behind for a later run to pick up.
- The runs that rent hardware (`perf-weekly`, `scale-weekly`) start by
  schedule or dispatch, never from a pull request.
- Nothing a `v*` tag publishes is built from a cache.

**As a maintainer.** Commit on `dev` and push. Every push to `dev`
runs `ci`, and runs on `dev` queue instead of cancelling each other, so
push a batch rather than single commits. A green run on `dev`
publishes the `:dev` image. Work that will stay red for more than a day
lives on a topic branch and comes in by pull request like a fork's.

**Cutting a release.** When `dev` holds a release:

1. Set the workspace version in `Cargo.toml` on `dev`, with
   `release: v0.MINOR.PATCH` as the commit subject, and push it.
2. Actions → `full` → Run workflow on `dev`, `release` = `0.MINOR.PATCH`.
   The run checks the version and that the tag is new, runs the whole
   grid once on that commit, and only when every job is green it tags
   `v0.MINOR.PATCH` on the tested commit, publishes the image, binaries,
   wasm bundle, SBOM and the GitHub Release from the bytes it tested,
   and moves `main` to the release.
3. Red means nothing was tagged or published: fix it on `dev` and run
   the same version again. A flaky job is rerun with "Re-run failed
   jobs" on the same run. After the tag exists a release is final: a
   bad one is fixed by the next PATCH, never by moving the tag.

**Dependency updates.** Dependabot (`.github/dependabot.yml`) opens
pull requests into `dev` every Monday: one grouped pull request of minor
and patch bumps per ecosystem (cargo, GitHub Actions, Docker and compose
images, the playground's npm packages), a separate one per major bump,
and a security update the day its advisory lands. `ci` and `deps-vet`
run on each like on any pull request, and a maintainer merges it by
squash after reading the vet table (see
[Dependency updates](#dependency-updates)) and the changelog of anything
that parses input or touches the network. Nothing merges itself: a green
matrix proves the broker still conforms, not that a new upstream release
is trustworthy. A cargo bump that moves a `[workspace.dependencies]`
version without its `wasm32` twin fails `dev/check-wasm-pins.py`; push
the matching pin to the same branch. The weekly `advisories` sweep
(`cargo deny`) files an issue for an advisory no update resolves yet.
Updates ship with the next release.

**Urgent fixes** take the same road: a commit on `dev`, then a release.
There is no hotfix branch, so a release never holds a change `dev` lacks.

## Dependency updates

**Cooldown.** Dependabot proposes a version only once it has been
published for 7 days, in every ecosystem and directory it watches
(`cooldown` in `.github/dependabot.yml`). A hijacked or broken release
is usually yanked within that week. Security updates skip the cooldown.

**The vet.** `deps-vet` (`.github/workflows/deps-vet.yml`, logic in
`dev/deps-vet.py`) runs on every pull request into `dev` that touches a
lockfile, a manifest, a workflow, a Dockerfile, a compose file or a k8s
manifest, Dependabot's and anyone else's. It compares the merge base
with the head and writes one table, in the job summary and as one
comment on the pull request, with a row for every version that moved,
new transitive packages included:

| Column | What it says |
|---|---|
| From -> To | the version change; `(new)` for a package the lockfile did not have |
| Published, Age | registry date (crates.io, npm, the action's release, the Docker Hub tag that points at the pinned digest, gcr.io's upload time, else the image config's `created` on ghcr.io); a date that cannot be fetched, or a placeholder such as 1970, is `unknown` |
| Advisories | OSV for the new version, plus `cargo deny check advisories` and `npm audit` on the head lockfiles; IDs the base branch's `deny.toml` ignores are listed, not counted |
| Supply-chain signals | a crate that gains a `build.rs` or becomes a proc-macro, is yanked, or whose lockfile checksum is not crates.io's; an npm version from another publisher than the previous one, a new install script, provenance dropped, a new dependency; the commit an action tag names; the image digest change |
| Verdict | `pass`, or `FAIL:` and every reason |

A row fails when the version is under 7 days old or its date is
unknown, when any advisory names it, or when a supply-chain signal is
unexplained. Two signals are explained by the table itself: a new
dependency whose own row passes (or that was already in the tree), and
a move to npm trusted publishing whose provenance names the repository
the previous version declared and the tarball the lockfile pins.

**Reading it.** Green, and the first line reads `Safe to approve: N
packages, all >= 7 days, no advisories, no supply-chain signals`:
approve after the usual changelog read. Red means do not approve until
every `FAIL` is explained:

- under 7 days: wait and re-run the job; the age only grows.
- date unknown: the registry was not reachable, is not queried (only
  crates.io, npm, GitHub, Docker Hub, gcr.io and ghcr.io are), or gave a
  placeholder date; re-run, or check the date by hand and write it in
  the pull request.
- an advisory: do not merge; move to a fixed version, or record why it
  does not apply in `deny.toml` on `dev` first.
- another publisher, a new install or build script, a new proc-macro:
  find out who released it and why (release notes, the upstream
  repository) and write the answer in the pull request before approving.

The rules come from the base branch's copy of the script, so a change
to them takes effect once it is on `dev`. Locally:
`dev/deps-vet.py check --base origin/dev --head HEAD` (add
`--cargo-deny "$(command -v cargo-deny)" --npm npm` for the two tools),
and `dev/deps-vet.py selftest` for the rules themselves.

## Build

```bash
cargo build -p antares-broker        # the `antares` binary
cargo test --workspace -j 2          # NOTE: -j 2 — default parallelism
                                     # OOM-kills the linker on small boxes
```

Integration tests that need services are env-gated and skip loudly:
`ANTARES_TEST_DATABASE_URL` (PostGIS), `ANTARES_TEST_NATS_URL` (JetStream),
`ANTARES_TEST_MQTT_URL` (mosquitto).

## The rules that are enforced

- **Spec-first.** Every normative behaviour is implemented from its ETSI
  CIM 009 V1.9.1 clause and the function carries a doc comment citing the
  clause number. The conformance ledger lives in `docs/spec/` (one file per
  clause; `python3 dev/spec.py check` gates format in CI).
- **Test-first.** Write the clause's tests before the implementation and
  watch them fail on the missing behaviour. Every test carries at least
  one negative assertion (what must NOT be in the response).
- **One clause = one commit**, message prefixed with the clause number
  (`5.6.6: …`), committed on a green targeted run (`cargo test -p
  <touched-crate> <filter> -j 2`) plus the clause's Robot TPs green against
  one local memory-store broker (`resources/variables.py` ships upstream's
  compose addresses, so a bare `robot` run overrides them the way
  `dev/etsi-run.sh` does):

  ```bash
  cargo build -q -p antares-broker -j 2
  ANTARES_HTTP_PORT=9377 ./target/debug/antares &
  cd ngsi-ld-test-suite && robot --variable url:http://localhost:9377/ngsi-ld/v1 \
    --variable temporal_api_url:http://localhost:9377/ngsi-ld/v1 \
    --variable notification_server_host:127.0.0.1 \
    --variable context_source_host:127.0.0.1 \
    --variable context_server_host:127.0.0.1 \
    --variable mqtt_broker_host:ngsi-ld-test-suite-mosquitto-container \
    TP/path/to/<tp>.robot
  ```

- **ETSI validation.** `STORE=<mode> dev/etsi-local.sh` runs the suite for
  ONE store mode locally (the one you touched); the CI cell matrix is the
  authority — the quick preset (file, postgres, timescale) runs all eleven
  suites per cell on every push to `dev`, the full seven-cell preset
  twice a week and in every release run.
- `cargo fmt` on touched crates; clippy is a CI wall
  (`unwrap_used`/`expect_used` denied outside tests, `unsafe_code` forbidden).
- Naming comes from the spec: types verbatim from CIM 009 §5.2, one public
  fn per spec operation; `Manager`/`Service`/`Util`/`Helper` are banned
  suffixes.

## Where things live

See the README's repository-layout table and [docs/README.md](docs/README.md).

## Versioning & releases

Semantic versioning, with the version's meaning defined by these surfaces:
the NGSI-LD API (pinned to ETSI CIM 009 V1.9.1 — spec-versioned, not
ours to break), the `ANTARES_*` environment variables
(docs/src/configuration.md), and the on-disk store formats (redb file
format version, Postgres migrations).

- **Pre-1.0**: `0.MINOR.PATCH` — breaking changes to env vars or store
  formats bump MINOR and are named in the release notes; PATCH is
  fixes/additions.
- **Store-format changes** always ship with a migration note (and for the
  file store, a format-version bump — the broker refuses mismatched files
  rather than guessing).
- **Releases** are `v*` tags created by the release run of `full` (see
  "Cutting a release"): the full seven-cell ETSI matrix is the release
  gate, the tag and the artifacts (multi-arch images, binaries, wasm
  bundle, SBOM) exist only after it is green, the examples job follows
  the tag, and the release notes are the commit subjects since the
  previous tag.

## Sign-off (DCO)

Contributions use the [Developer Certificate of Origin](https://developercertificate.org/):
add `Signed-off-by: Your Name <email>` to each commit (`git commit -s`).
No CLA — the DCO plus the EUPL-1.2 inbound=outbound rule is the whole
agreement.
