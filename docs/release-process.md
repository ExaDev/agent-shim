# Release process

## Versions

Every push to `main` that passes the required jobs runs `xtask release --execute`. From the Conventional Commits since the last `vX.Y.Z` tag it decides whether a release is warranted: `feat` is a minor release; `fix`, `perf`, `revert`, `refactor`, `docs` and `build` are patches; a breaking change is a major whatever its type. It writes `CHANGELOG.md` and the workspace version, commits `chore(release): X.Y.Z [skip ci]`, tags it and pushes both over SSH with a deploy key, which the branch ruleset names as a bypass actor. `sh scripts/rust.sh xtask release --dry-run` reports what a release would be without writing anything.

A merge made with the workflow token starts no push run, so the dependency auto-merge dispatches `ci.yml` itself; `xtask check-repo` holds both workflows to that.

## The same run builds and publishes

A push made by a workflow starts no new run, so building and publishing are later jobs of the release run, gated on its outputs. They check out `main`, which holds the release commit.

Each platform (macOS, Linux and Windows, on arm64 and x64) is built natively on a runner of that platform, and a smoke-test job per platform runs the built binary. The Linux binaries are built in a container of the oldest distribution they are to start on, whose C library is the oldest they then need. The builds and smoke tests also run on every pull request. Nothing is published unless all of them pass.

- **GitHub Release**: the binaries with their checksums, the Windows archives, `install.sh` and the schemas, each schema's `$id` stamped with this release's own URL. A schema an editor refers to stays at the version it was written against, unlike the installer, which wants the newest release.
- **npm**: `xtask dist-npm` writes, from the built binaries, one package per platform holding the binary and the wrapper packages that depend on all of them at the exact version. Nothing of this is committed. The platform packages are published before the wrappers. npmjs.com uses OIDC trusted publishing, which is registered per package on npmjs.com, so a new package name needs its first publish and its registration done by a maintainer.
- **GitHub Packages**: the platform packages and the `@exadev` wrappers, in a job of its own, since GitHub Packages has no OIDC exchange and a job holding `id-token: write` would attempt one.
- **Homebrew and Scoop**: the formula and manifest are regenerated from the release's checksums and pushed to `ExaDev/homebrew-agent-shim` and `ExaDev/scoop-agent-shim`, then installed and checked.

The Homebrew jobs install through `.github/actions/brew-install`, which keeps brew's output off the runner's pipe and judges the install by what it produced.

## Merging pull requests

A pull request labelled `automerge` is merged by `ExaDev/merge-when-green` once the `Required checks` job has succeeded on its head commit, it is not a draft and every review thread is resolved. The merge is a fast-forward of the head commit onto `main`, so a branch must be linear and up to date; `ExaDev/merge-when` rebases one that is behind. `Required checks` needs every other job, and `xtask check-repo` fails if a job is added without being listed there.
