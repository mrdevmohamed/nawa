# Changelog

## Unreleased — protected core packages

- `nawa` and `glibc` cannot be removed: `nawa remove` (including
  `--force`, `--dry-run` and the `--json` machine API the store uses)
  refuses them and anything an installed protected package requires,
  directly or transitively. `autoremove` treats them as roots, so
  their dependency closure is never orphaned; group removal, package
  replacement and `history undo` likewise cannot retire them.
  Upgrading or reinstalling them is unaffected.

## Unreleased — build isolation defaults (security)

- Build sections no longer inherit nawa's environment by default: the
  default isolation level is now `env` (was `none`), and the `env`
  whitelist is actually enforced — the non-sandbox section runner now
  clears the environment before applying the whitelist, so a poisoned
  or stray variable in the caller's environment (e.g. `CFLAGS`) cannot
  leak into a build. Profile compiler flags are the only source of
  `CFLAGS`/`CXXFLAGS`/`LDFLAGS`; values in nawa's own environment are
  ignored. `--isolation none` remains available as an explicit opt-in
  (profile `[build] isolation` and `--isolation` still win over the
  default; Faseela CI already passes `--isolation sandbox`).
- The signing-key variables `NAWA_SIGN_KEY`, `NAWA_KEYS_DIR` and
  `NAWA_SIGN_KEY_B64` are stripped from build-section environments at
  every isolation level, including `none`, and can never enter the
  whitelist via a profile or fetch table. Recipe code running as root
  no longer learns where — or what — the signing key is.
- Archives are normalised at every isolation level, including `none`:
  `.PKGINFO` always records `source_date_epoch` and `build_id` instead
  of a wall-clock `build_date`. `--use-cache` at `--isolation none` now
  warns that it is ignored instead of silently doing nothing.

## Unreleased — security: embedded keys never trusted, legacy rollback gated

- A self-signed archive or repository index (signed only by the key
  embedded in its `.sig` file) is no longer accepted as trusted when no
  trust store is configured, and unsigned archives/indexes are refused
  without an explicit `--allow-unsigned` even on a fresh root with an
  empty trust store. With `--allow-unsigned` such content installs
  unauthenticated and is recorded as unsigned provenance, never as
  detached-signature provenance. Systems that seed
  `/etc/nawa/trusted-keys` (Faseela images) are unaffected on the
  repository path.
- `nawa rollback` refuses a legacy undo record with no artifact digest
  (which previously reinstalled the version-named cache archive with
  `allow_unsigned` hardcoded) unless `--allow-unsigned` is passed;
  `nawa history undo` likewise refuses an artifact with no provenance
  record without `--allow-unsigned`. Detached/local-build/unsigned
  restores now carry their recorded authentication through instead of
  downgrading provenance, and a retained detached signature is
  re-verified against the current trust store or the signer pinned in
  the provenance record — never against its embedded key alone.
- Recording an install's artifact digest/provenance is now fatal on
  failure instead of warning-only, so an install can no longer silently
  demote itself to the unauthenticated legacy rollback path. Bytes first
  accepted unsigned and later verified properly have their provenance
  record upgraded.

## Unreleased — machine API (`--json`) for the Faseela store

- Dry-run plans no longer need write access to the package database:
  `install`/`update`/`group install --dry-run` used to open a
  transaction under the exclusive database lock before showing the
  plan, so an unprivileged GUI failed with "cannot open the package
  database lock /var/lib/nawa/lock — Permission denied" on any system
  where the lock is root-owned. Dry-run plans are now plain reads
  under a shared lock (opened read-only; no transaction, no journal,
  no hook retry), as `remove`/`upgrade`/`rollback --dry-run` already
  were; `autoremove --dry-run` and `history` listing likewise moved
  from the exclusive lock to the shared one, and
  `install <archive> --dry-run` now actually changes nothing instead
  of installing. Privileged applies keep the exclusive lock
  unchanged.

- Concurrent read commands refreshing the same repository cache no
  longer break each other: the index/signature refresh (and the
  freshness marker, archive signature and sync revision writes) used
  fixed `.part` transfer names, so parallel processes — the store
  spawns `group list --available` and `outdated --from repo`
  together at startup — could rename/remove each other's transfer
  mid-flight and fail with a bare `No such file or directory
  (os error 2)`. Transfer names are now unique per process, as
  archive downloads already were.

- `search`, `info` and friends now work on a fresh system with no
  synced recipe tree: the configured tree
  (`/usr/share/nawa/recipes`) is populated only by privileged
  `nawa sync` and ships in no package, so read-only commands that
  need recipes (`search`, `info`, `outdated`, `why --tree`, `deps`,
  `recipe check`, dry-run install/update/group/autoremove plans)
  fetch the signed `[recipes]` bundle from the configured repository
  — index signature and bundle sha256 verified exactly as `sync`
  verifies them — into a revision-keyed cache
  (`<root>/var/cache/nawa/recipes/`, or the per-user
  `$XDG_CACHE_HOME/nawa/recipes/` when the system cache is not
  writable), instead of failing with "recipe not found" for packages
  the repository has. Offline serves an already-cached tree; offline
  with no cache errors honestly, naming `nawa sync`. Privileged
  applies and source builds never use the per-user cache and do not
  auto-sync (binary installs still need no tree; recipe-backed work
  fails naming `nawa sync`), root never reads the per-user cache,
  and `nawa sync` is unchanged. `nawa clean metadata` sweeps the
  recipes caches too.

- Group catalogs (`groups.toml`) may declare optional bilingual
  `name_en`/`description_en`/`name_ar`/`description_ar` per group;
  `group list --available --json` emits them when present and omits
  them when absent (schema stays 1, consumers fall back to
  `name`/`description`). Unknown catalog fields are now rejected.

- Read-only commands no longer need a writable system cache: when
  `<root>/var/cache/nawa/remote/` is root-owned or absent (a fresh
  system), `group list --available`, `outdated --from repo`,
  `repoquery`, `makecache` and dry-run install/update/upgrade/group
  plans cache repository metadata under the per-user cache
  (`$XDG_CACHE_HOME/nawa/remote/`, else `~/.cache/nawa/remote/`)
  instead of failing with `Permission denied`. Signature, freshness
  and digest verification are identical in both locations; privileged
  applies keep using the system cache and root never reads the
  user-writable cache. `nawa clean metadata` also sweeps the per-user
  cache for unprivileged callers.

- `--json` on `search`, `info`, `query`, `outdated`, `repoquery`,
  `group list`/`info` and the `install`/`update`/`group install`/
  `upgrade`/`remove` plans: exactly one JSON document on stdout
  (`"schema": 1`), status/progress lines on stderr, failures as a JSON
  error document on stderr. Schema and contract: `docs/machine-api.md`.
- `nawa upgrade [NAME...]` upgrades only the named packages (plus
  dependencies the new versions require); no names keeps the old
  upgrade-everything behaviour. Naming a package that is not installed
  is an error.
- `nawa outdated --from repo` lists updates against the binary
  repository index (the `upgrade` truth) instead of the local recipes.
- `nawa group list --available` lists every group the repository's
  signed catalog publishes, marked with its installed state.
- `nawa remove NAME...` removes several packages in one transaction,
  dependents first, validating every name before removing anything;
  `remove --dry-run` shows the plan. A dependent outside the removal
  set now refuses the invocation up front instead of after the prompt.
  `query PATTERN` with no match exits 1 even on an empty database.
- Polkit actions for GUI privilege prompts ship in
  `dist/polkit/org.faseela.nawa.policy`
  (`org.faseela.nawa.install`/`remove`/`upgrade`/`sync`/`manage`,
  install to `/usr/share/polkit-1/actions/`).
- `revdep --json` keeps its document shape; its failures now use the
  shared JSON error document.

## Unreleased — removed: migration subsystem and SystemPlan

- The migration lifecycle is gone: `nawa system migrate` (list/show/status/
  plan/apply/resume) and `nawa system plan` no longer exist, together with
  the SystemPlan layer, migration records, boot snapshots, the mutation
  gate, the coordinator/approval/pinning path and the
  `MigrationPermit`/`MigrationInstall`/`LegacyInitHandoff` plumbing.
  Rationale: migration was never shipped — production apply always
  refused — so the subsystem was unshippable dead code carrying a
  security-critical lock gate and snapshot machinery.
- `nawa system status`, `nawa system profile show` and
  `nawa system explain init-system` remain, as do the shared
  system-intelligence parts (observation, capability/provider metadata,
  profiles and policy). The design doc is split accordingly:
  `docs/design/system-intelligence-and-migrations.md` becomes
  `docs/design/system-intelligence.md` with the migration sections removed.
- `nawa upgrade` no longer shows an init-transition preview; it upgrades
  ordinary packages only. A package transaction never switches the running
  init, and installing a package that owns `/usr/bin/init` over another
  provider's is now a plain file conflict.
- Stale on-disk records are inert litter, not data: nawa does not
  auto-delete `<root>/var/lib/nawa/migrations/` — administrators should
  remove it by hand.
- Unchanged by this removal: first installs into a fresh root still work
  under `umask 0002`; nawa creates state and cache directories without
  group or other write permissions.

## Unreleased — package relations schema 1 / signed repository index v5

- `deps-all` and the upgrade order now place a package's runtime requirements
  before the package (in addition to its build dependencies). Archives that
  declare relations are verified against the installed state, so installing
  `rust` before the `gcc` it requires failed once every recipe carried
  `[relations]`. Requirements without a recipe are ignored and a runtime-only
  cycle is tolerated; build-time cycles are still errors.
- Add normalized runtime package-version requirements, conflicts and explicit
  replacements through recipe metadata, `.PKGINFO` and signed repository v5.
- Extend the existing deterministic resolver with range propagation, projected
  conflict checks and explicit dependent-first replacement actions in the current
  package transaction/WAL. Legacy v1-v4 relation metadata remains unknown.
- Relations never retire an init provider: ordinary package replacement
  cannot remove an init provider.
- Preserve v1-v4 repositories and ordinary package behavior; v5 is opt-in and
  publishers cannot downgrade/drop an archive's declared relation metadata.

## Unreleased — removed: runit service subsystem (`nawa service`)

- `nawa service` (list/status/enable/disable/start/stop/restart) is gone,
  together with the `/etc/runit/runsvdir/default` link handling and the
  `sv` live control.
- Rationale: the distribution moved PID 1 to systemd; the faseela-repo
  removed runit and runit-services packaging entirely, and service
  enablement policy now lives in `systemd-units`' `80-faseela.preset`.
  Managing runit services from the package manager kept a dead supervisor
  alive in nawa's code and its completion scripts.
- Package installs and upgrades no longer consult `/etc/runit/disabled`
  when staging files (the "keep disabled runsvdir links" skip is dead
  code without runit packaging). Existing admin marker files, if any,
  are left untouched — nawa never deletes them.
- Systemd service management belongs to `systemctl`, not to a package
  manager.

## Unreleased — cli: readable errors and no noise for unprivileged runs

- Top-level errors are rendered over several lines: the message first, then
  each underlying cause indented as `caused by:` (without the `(os error N)`
  suffix), instead of one colon-joined line. Colors follow the existing
  `NO_COLOR` / `NAWA_COLOR` policy.
- A permission-denied failure of a normal user now ends with a hint telling
  them to re-run the same command with `doas`/`sudo` (or as root when neither
  is installed).
- The package database lock error now reads `cannot open the package database
  lock <path>`.
- Unprivileged runs (`nawa update`, queries) no longer print `could not lock
  plugin event outbox` when the root-owned outbox is unreadable to them; the
  pending events are delivered by the next privileged command.

## Unreleased — repo-update: incremental repository index updates

- Add `nawa repo-update`. It builds the next schema-2/3 index from the previous
  signed index plus a delta (`--add-entries`, `--remove`, `--drop`) without
  opening any archive, instead of re-reading every archive like `repo-create`.
- The base index is verified against `--trust-key` over the exact bytes that
  are then parsed; an unverified base is refused. The result is always signed.
- Newest-per-name selection is the same `vercmp` rule as `repo-create`. Removing
  the indexed archive of a package without a replacement is an error (use
  `--drop NAME` to remove a package on purpose); archive file names are
  immutable, so re-adding one with a different sha256/size is an error.
- `validity` is refreshed on every update, so `repo-update` with no delta also
  renews an index that is close to its 90-day expiry.
- `repo-create` now shares its atomic write with `repo-update` (no behaviour
  change). Unit tests check that `repo-update` equals `repo-create` over the
  resulting archive set.

## Unreleased — fix: shared paths and merged-usr symlinks

- A staged symlink that already points exactly where the installed one does
  (e.g. base-files' `/bin -> usr/bin`) is no longer reported as a file
  conflict because another package's database entry also lists `/bin`.
- Upgrading or removing a package no longer deletes paths that another
  installed package also lists. Previously a stale `/bin`, `/lib` or `/sbin`
  entry left behind by an older package could make `nawa upgrade`/`remove`
  delete the merged-usr symlinks themselves.

## Unreleased — fix: fetch-phase env lost at isolation none

- At `--isolation none` (the default) the `[fetch.*]` build-time environment
  (`CARGO_HOME`, `CARGO_NET_OFFLINE`, `GOFLAGS`, ...) was computed but dropped,
  so an offline `cargo build` looked in the default, empty Cargo home and failed
  with `no matching package named ...` although the fetch had succeeded. The
  additions are now appended to the profile env at `none`. Add a regression test.

## Unreleased — fix sandbox device staging mounts

- Keep the temporary bind mounts under the sandbox build scratch `devnodes/`
  writable, just like their final `/dev/*` mounts. They are device interfaces,
  not ordinary build-root files; strict read-only setup must not try to remount
  them read-only. Add a regression test for staged device paths and nearby
  paths that must remain subject to normal read-only handling.

## Unreleased — build: remove checked-in Cargo vendor tree

- Remove `vendor/`, the Cargo source-replacement config, and the obsolete
  `scripts/vendor-nawa.sh` generator.
- Keep `Cargo.lock` as the dependency version and checksum authority.
- Fetch dependencies with `cargo fetch --locked` (or Nawa's
  `[fetch.cargo]` phase), then compile with
  `cargo build --release --offline --locked`.
- Bootstrap builds must fetch before their offline compile; ordinary package
  builds use Nawa's lockfile-keyed Cargo fetch cache.

## Unreleased — feat: fetch phase, multiple sources and recipe-local assets

Design: `docs/design/fetch-phase.md`. Existing recipes keep working unchanged
and keep byte-identical build ids (pinned by a golden test).

- New `nawa fetch [<name>...|--all] [--isolation <level>] [--sources-only]
  [--offline] [--allow-degraded]`: downloads and verifies every external
  source, then runs the recipe's fetch backends, so that later builds can run
  with no network. `--sources-only` needs no toolchain; `--offline` is a
  verify-only check that every cached entry exists and is complete.
- New `nawa build --offline` (also `NAWA_OFFLINE`): every download is refused,
  only cached and verified entries are used.
- New `nawa recipe check [<name>|--all]`: source-independent warnings for
  assets, unknown tables and keys, unknown placeholders and fetch
  anti-patterns. Local files only, no network.
- Recipes can declare several external sources with `[[package.sources]]`
  (`name`, `url`, `sha256`, `mirrors`, `unpack`, `into`, `strip_components`),
  each with its own sha256 and cache entry, plus `workdir` and a new
  `%{srcroot}` placeholder. The new form cannot be mixed with the legacy
  `source` / `sha256` / `mirrors` keys.
- Recipes can ship files next to the recipe with `[assets] include = [...]`.
  Only declared paths are staged, read-only, at `%{assetsdir}`
  (`NAWA_ASSETSDIR`); symlinks and special files are refused, and the assets
  are part of the build id.
- `[fetch.go]` and `[fetch.cargo]` (`dir = "."`) fetch language dependencies
  from the lockfile: `go mod download && go mod verify`, and
  `cargo fetch --locked`. The fetch runs in the sandbox with the network open;
  the build that follows is offline. Entries are cached under
  `NAWA_SRCCACHE`, keyed by the lockfile bytes (and the Cargo version for
  Cargo). A missing `go.sum` / `Cargo.lock` is a hard error; an already
  vendored Go project skips the fetch. `NAWA_GOPROXY` (`https://` or
  `file://`) overrides the Go proxy and `NAWA_FETCH_TIMEOUT` the 1800 s limit.
- The source cache now lives at `<srccache>/sha256/<digest>` with per-digest
  locks; entries from the old layout are reused when their bytes verify.

## Unreleased — fix: Ctrl+C and crashes can no longer corrupt an install

- SIGINT / SIGTERM / SIGHUP are deferred while an install or removal changes
  the system instead of killing nawa on the spot. Before the db entry is
  written the step is rolled back (files and db, nothing half-installed);
  after it, the current package is simply finished. Between packages nawa
  stops and exits with status 130. Pressing Ctrl+C three times forces an
  immediate exit, which is safe because of the next point.
- Every file move is written to an on-disk journal first
  (`<root>/.nawa/bak-*.journal`). The next nawa that takes the exclusive
  database lock replays it: an unfinished transaction is rolled back
  (including a db entry that was only partly written), a finished one is
  cleaned up, and leftover staging directories are removed. This also covers
  SIGKILL, an OOM kill and power loss (the journal is fsynced every 32
  entries and before the db is touched).
- A `Tx` that is dropped without commit (early return, panic) rolls back.

## Unreleased — fix: runit service control

- `nawa service start|stop|restart <name>` control a running service through
  `sv` using the full runsvdir path (a bare name resolves against `$SVDIR`,
  which does not exist here, so the old `sv up <name>` hint never worked).
- `enable --now` waits for runsv to pick the service up and starts it;
  `disable --now` stops it first, then removes the link.
- `disable` records the choice in `/etc/runit/disabled/<n>`; package installs
  and upgrades no longer recreate a runsvdir link the admin disabled
  (`enable` clears the marker).
- `status` no longer reports "down" for services that are merely disabled or
  not yet picked up by runsvdir, and shows `sv status` output as-is.

## Unreleased — feat: update from binary repositories

- `nawa update` keeps building from source by default; choose `--from repo`
  (or `--from-repo` / `-r`) for repository-only updates, `--from auto` to use
  repository archives when they are at least as new as the local recipes and
  otherwise build, or `--from ask` to choose interactively. `--build` / `-b`
  explicitly keeps source builds. `--repo DIR_OR_URL` selects the repository
  for one run; without it, the configured repository is used.
- Repository-only updates preflight every package in the complete plan and
  reject missing, wrong-architecture, or stale entries before installing
  anything. `nawa upgrade` remains the direct index-based binary updater.

## Unreleased — ux: sizes in the install plan, readable download output

- `nawa install` / `update` print a table (package, version, source, download
  size, installed size, reason) and the totals, like `dnf`.
- Repository indexes record each archive's `size` (bytes) and `installed_size`;
  older indexes still parse (sizes show as `-`, the totals say how many are unknown).
- Downloads on a terminal show `name  12.0 MiB / 48.0 MiB  25%` on one updating
  line; small files (index, signatures) stay silent.
- Redirect hops are no longer printed (the signed CDN URLs were hundreds of
  characters); `NAWA_VERBOSE=1` prints host and path.

## Unreleased — feat: automatic package slimming (strip, cleanup, `-doc`/`-lang` split)

- New `src/slim.rs`, run by the build engine between `install` and the
  archive: removes junk files (libtool `*.la`, `share/info/dir`,
  `charset.alias`, `perllocal.pod`, `.packlist`), splits man/info/doc into
  `<name>-doc` and gettext catalogs into `<name>-lang` (separate
  `.nawa.tar.zst`, same version/rel, `rundeps = <name>`), and strips ELF
  files (`--strip-unneeded`; `--strip-debug` for `*.a`, `.o`, unsigned `.ko`).
  A split that would empty the main package is skipped; `rustlib`, `/boot`,
  `/usr/lib/debug` and `/usr/src` are never stripped.
- Opt-outs: recipe `[slim] strip|cleanup|split = false`, profile
  `[build] slim = false`, environment `NAWA_SLIM=0|1` (wins).
- The slimming rules version is part of the build id: `--use-cache` rebuilds
  archives made before this change.
- `repo-create` / `sign` need no change: sub-packages are ordinary archives.

## Unreleased — fix: `nawa deps <pkg>` ignored the dependencies of an installed package

- `nawa deps <name>` seeded the resolver with the installed set, the requested
  package included, so for an installed package it printed nothing and never
  looked at its dependencies. A package that ships in the rootfs but is being
  rebuilt (glibc in the min build rootfs) therefore never got its build tools
  (bison) installed, and its configure failed with "critical programs are
  missing". The requested package is now always walked: its missing
  dependencies are listed first and the package itself last, as for an
  uninstalled one. `deps-all` is unchanged (it still skips what is installed).

## Unreleased — feat: `nawa revdep` — find broken shared-library links

- New `nawa revdep [name...] [--lib-dir DIR]... [--ignore GLOB]... [--no-symlinks]
  [--unowned] [--scan-dir DIR]...`: reads every ELF file owned by the installed
  packages (db file lists) with the existing goblin reader (`lint::parse_elf`)
  and checks each `DT_NEEDED` the way the loader resolves it: RPATH/RUNPATH with
  `$ORIGIN`, `--lib-dir`, `/etc/ld.so.conf` + includes, `/etc/ld-musl-*.path`,
  then `/lib /usr/lib /lib64 /usr/lib64 /usr/local/lib`. A candidate must have
  the same ELF class and machine as the file needing it (a 32-bit library does
  not satisfy a 64-bit program; reported as "wrong architecture"). Also checks
  the ELF interpreter and dangling symlinks.
- `--unowned` (or `--scan-dir`) additionally walks `/usr /bin /sbin /lib /lib64
  /opt` (or the given dirs) with `walkdir` and checks files no package owns,
  reported under "(not owned by any package)".
- Output is grouped by package and ends with the list of packages to rebuild;
  exit status 1 when anything is broken. Takes the shared db lock; all lookups
  happen inside `--root`. No new dependencies.
- Automatic check: after `install`, `update` and `remove` nawa re-checks what
  the change can have broken (the changed packages plus every installed
  package that lists them in its run-dependencies) and prints a warning on
  stderr; the command's exit status is unaffected. `NAWA_NO_REVDEP=1` turns it
  off.
- `--json` prints one JSON document (`ok`, `scanned`, `packages` with the
  missing libraries and their providers, `unowned`, `rebuild`); the exit
  status is still 1 when something is broken.
- Missing libraries come with suggestions (disable with `--no-suggest`): the
  packages whose locally built archive in `<builddir>/out` ships the file
  (read from the archive's file list), else a recipe named like the library
  (`libpng16.so.16` → `png`/`libpng`), with the `nawa install` hint, or
  "installed but lacks the file" when the provider is already installed.
- `scripts/check-rootfs.sh ROOTFS` runs `nawa --root ROOTFS revdep --unowned`
  as a last gate for bootstrap/rootfs builds (exit 1 on broken links).
- `lint::ElfInfo` gained `interp`, `is_64` and `machine`; `install` gained
  `resolve_in_root` (`exists_in_root` is now built on it, both `pub(crate)`).

## Unreleased — feat: `nawa sync` — signed recipe tree from the repository

- New `nawa sync [--repo <dir-or-url>] [--force] [--allow-unsigned]`: fetches
  the newest recipe tree published by the repository and installs it at the
  configured `recipes` path. Replaces shipping the tree as the `nawa-recipes`
  package, whose pinned source always lagged the code it was cut from.
- The tree is carried by the signed `index.toml` (`[recipes]` rev / file /
  sha256), so it gets the same checks as `nawa upgrade`: trusted key,
  signature, rollback (`index.seen`) and freeze (`expires`) protection; the
  tarball must match the sha256 in the authenticated index.
- The tree is unpacked beside the target and swapped in with two renames
  (an interrupted sync never leaves a mixed tree); an archive without any
  `recipe.toml` never replaces a working tree. The synced revision is kept in
  `<root>/var/lib/nawa/recipes.rev`; syncing the same revision is a no-op.
- `nawa repo-create --recipes <dir> --recipes-rev <rev>` packs the tree
  (`recipes-<rev>.recipes.tar.zst`, deterministic, `.git` skipped, symlinks
  refused) and records it in the index; `--sign` signs it as before.

## Unreleased — feat: system config `/etc/nawa/nawa.toml`, default repository, install from repo or build

- New config layer `/etc/nawa/nawa.toml` (dir overridable with
  `NAWA_SYSCONFDIR`) below the project `nawa.toml`: precedence is now
  flag > env > nawa.toml > /etc/nawa/nawa.toml > default. `nawa init --system`
  writes it; the `nawa` package ships it (`dist/nawa.toml`, kept in sync
  with `config::system_template()` by a unit test; recipe rel 2).
- Built-in default repository
  `https://raw.githubusercontent.com/mrdevmohamed/faseela-repo/main`
  (`repo = ""` / `none` switches it off). `nawa upgrade` uses it too.
- New key `install_mode` (`NAWA_INSTALL_MODE`): `auto` (default) | `repo` |
  `build` | `ask`. `nawa install <name>` takes each package from the
  repository when it has it (at least as new as the recipe, right
  architecture), otherwise builds it. Flags: `--build/-b`, `--from-repo/-r`,
  `--from <mode>`, `--repo <dir-or-url>`. The plan lists `[repo ]`/`[build]` per
  package; `repo` mode fails before touching anything; `auto` falls back to a
  build when the repository is unusable or a download/verification fails.
  Repository-only packages (no recipe) install as binary packages.
- `upgrade::open_repo` / `fetch_entry` extracted from `upgrade` (same
  trust, signature, freshness and archive checks) and shared with `install`.
- `nawa update` and `bootstrap/build-packages-inner.sh` always build
  (`--build`), so stage builds stay reproducible source builds.
- Tests: config layering/defaults (config.rs), `choose` prompt (confirm.rs),
  `tests/repo_install.rs` (auto / --build / --from-repo / binary-only /
  fallback / system-config precedence). Existing integration test helpers pin
  `NAWA_SYSCONFDIR` and `NAWA_INSTALL_MODE=build`.

## 1.0.0

Renamed from `dpm` to **nawa** (Arabic نواة, "the date stone a seedling grows
from"). This is a clean break, not a drop-in upgrade:

| was | now |
|---|---|
| binary / crate `dpm` | `nawa` |
| `dpm.toml`, `DPM_*` env vars | `nawa.toml`, `NAWA_*` |
| `*.dpm.tar.zst` archives | `*.nawa.tar.zst` |
| `/var/lib/dpm`, `/var/cache/dpm`, `/etc/dpm` | `/var/lib/nawa`, `/var/cache/nawa`, `/etc/nawa` |
| signed message `dpm-v1:sha256:<hash>` | `nawa-v1:sha256:<hash>` (old signatures do not verify) |

First release as a standalone project. The code is the `pkgmgr` 0.8.0 tree of the
mydistro repository (history before this release lives there), with the version
bumped to 1.0.0.

- Own repository: sources, tests, vendored crates, smoke scripts, CI.
- `scripts/smoke-v06.sh` no longer needs a distribution recipe tree
  (`RECIPES=` overrides it; default is an empty fixture directory).

### Known issues

- `ureq` 2.x (`proxy-from-env`) ignores `NO_PROXY`: with `HTTP(S)_PROXY` set,
  requests to `127.0.0.1` also go through the proxy. Four `fetch::` unit tests and
  `scripts/smoke-v06.sh` fail on such hosts; unset the proxy variables to run them.
