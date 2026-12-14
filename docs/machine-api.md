# Machine API (`--json`)

The stable interface a GUI store or script drives instead of parsing the
human tables. This is the surface the Faseela store is built on.

## Contract

- Every `--json` invocation prints **exactly one JSON document on
  stdout**. Status, progress and summary lines move to stderr, so stdout
  is never polluted by human text.
- Every document carries `"schema": 1` and `"command": "<name>"`.
  Within a schema version fields are only added, never renamed or
  removed.
- A failure prints one JSON error document on **stderr** and exits
  non-zero (1, or 130 when interrupted):

  ```json
  {"schema":1,"error":{"message":"install curl","causes":["disk full"]}}
  ```

  `message` is the outermost context; `causes` is the chain under it,
  outermost first.
- A lookup with no match (`search`, `query PATTERN`, `repoquery`) still
  prints its document with an empty result list, and exits 1 — the same
  exit-code contract as the human form. A state report with nothing to
  do (`outdated`, an empty plan) exits 0.
- Sizes are bytes; `null` means unknown (for example a source build's
  installed size).
- Mutations still require `--yes` when stdin is not a terminal, exactly
  as in human mode. The intended GUI flow is: `--dry-run --json` to get
  the plan, confirm in the GUI, then re-run with `--yes` (and
  `--from-repo` for installs, so a store never silently starts a source
  build). With `--json` but without `--dry-run`, the plan document is
  printed before applying; progress lines on stderr (`[n/total] …`)
  remain the progress source for now.

## Commands

### `nawa search TERM [--glob] --json`

```json
{"schema":1,"command":"search","term":"zip","results":[
  {"name":"zip","version":"3.0","rel":2,"arch":"x86_64",
   "summary":"Info-ZIP compression utility","license":["Info-ZIP"],
   "category":"tools","installed":true,"installed_version":"3.0-2"}]}
```

`category` is the recipe's parent directory in the recipes tree
(`recipes/<category>/<name>/`), or `null` for a recipe directly under
the tree root. `installed_version` is `null` when not installed.

### `nawa info NAME --json`

The search result object plus `recipe_path`, `source` (URL or `null`
for a meta package), `source_sha256_pinned`, `depends`
(`build`/`run`/`check` lists), `sandbox` (`network`/`sysfs` booleans)
and `installed_detail` (`null`, or version/rel/arch/reason/
install_date/size/files/run_deps).

### `nawa query [PATTERN] [-e|-d] --json`

```json
{"schema":1,"command":"query","packages":[
  {"name":"curl","version":"8.9","rel":1,"arch":"x86_64",
   "reason":"explicit","install_date":1700000000,"size":4096,
   "run_deps":["glibc"]}]}
```

Sorted by name. `reason` is `explicit`, `dependency` or `group`.

### `nawa outdated [--from recipes|repo] --json`

```json
{"schema":1,"command":"outdated","source":"repo","updates":[
  {"name":"curl","installed":{"version":"8.9","rel":1},
   "available":{"version":"8.10","rel":1}}]}
```

`recipes` (default) compares against the local recipe tree; `repo`
compares against the binary repository index — the list
`nawa upgrade` applies, which is what an updates page wants.

### `nawa repoquery NAME [--repo-id ID] --json`

One result per enabled repository that has the package:
`repository`, `name`, `version`, `rel`, `arch`, `size`,
`installed_size`, `sha256`, `file`, `run_deps`, `provides`
(the last two `null` when the index schema does not declare them).

### `nawa group list [--available] --json`

Installed groups by default (`id`, `installed: true`, `installed_at`,
`source_repository`, `packages`). With `--available`, every group the
repository's signed catalog publishes: `id`, `name`, `description`,
`installed` (boolean), `mandatory`, `default`, `optional`, plus the
optional bilingual fields `name_en`, `description_en`, `name_ar` and
`description_ar` when the catalog's `groups.toml` declares them. The
bilingual fields are additive within schema 1 and are **omitted**
(never `null`) when the catalog does not declare them, so a consumer
falls back to `name`/`description` for any missing localization:

```json
{"schema":1,"command":"group list","groups":[
  {"id":"dev","name":"Development",
   "description":"Compilers and build tools",
   "name_en":"Development",
   "description_en":"Compilers and build tools",
   "name_ar":"التطوير",
   "description_ar":"المترجمات وأدوات البناء",
   "installed":false,"mandatory":["git"],"default":["cmake"],
   "optional":["gdb"]}]}
```

### `nawa group info ID --json`

The installed group's record with per-package state
(`name`, `installed`, `version`, `reason`).

### Plans: `install` / `update` / `group install` with `--json`

```json
{"schema":1,"command":"plan","dry_run":true,"repository":"https://…",
 "packages":[
   {"name":"curl","version":"8.10","rel":1,"source":"repo",
    "download_size":123456,"installed_size":654321,
    "sha256":"…","reason":"explicit"}],
 "totals":{"download_size":123456,"installed_size":654321,
           "unknown_installed_size":0}}
```

Packages are in install order. `source` is `"repo"` or `"build"` — a
store should refuse (or separately confirm) a plan containing
`"build"` rows. An empty plan is `"packages": []` with zero totals.
`--json` is not supported for archive installs (there is no plan);
install by name instead.

### `nawa upgrade [NAME...] [--dry-run] --json`

With names, only those packages are upgraded (plus dependencies the
new versions require); without, everything outdated. Naming a package
that is not installed is an error.

```json
{"schema":1,"command":"upgrade","dry_run":true,
 "packages":[
   {"name":"curl","action":"upgrade",
    "installed":{"version":"8.9","rel":1},
    "available":{"version":"8.10","rel":1,"arch":"x86_64",
      "size":123456,"installed_size":654321,"sha256":"…","file":"…"}}],
 "removals":[],"blocked":false,"notes":[]}
```

`action` is `"upgrade"`, or `"install"` for a dependency pulled in by
the new versions (`installed` is then `null`). `removals` lists
installed packages resolution requires removing. When `blocked` is
true the plan must not be applied; `notes` carries the assessment
lines and the command exits non-zero.

### `nawa remove NAME... [--dry-run] --json`

Several packages in one invocation, one transaction, dependents
first. Every name is validated before anything is removed: an unknown
a protected package (`nawa`/`glibc`) or a package one of them
requires (even with `--force`), or a dependent outside the removal
set (without `--force`), refuses the whole invocation with a JSON
error document.

```json
{"schema":1,"command":"remove","dry_run":true,
 "packages":[
   {"name":"app","version":"1.0","rel":1,"size":4096,"files":12,
    "dependents":[]}]}
```

`dependents` lists installed packages outside the removal set that
still require this one.

## Privileges (polkit)

Reads (`search`, `info`, `query`, `outdated`, `repoquery`,
`group list`) need no privileges. Dry-run plans
(`install`/`update`/`group install`/`remove`/`upgrade`/`autoremove`
with `--dry-run`) are reads too: they hold the package-database lock
shared (opened read-only, so a root-owned `/var/lib/nawa/lock` is
fine), open no transaction and write no journal, so an unprivileged
GUI can always prepare a plan. A concurrent privileged apply waits
for the plan's shared lock rather than changing the database under
it; only if the lock file cannot be opened at all does a plan read
unlocked, in which case it may be stale but still changes nothing.
Repository metadata is normally
cached under `<root>/var/cache/nawa/remote/<key>`; when that system
cache is not writable by the calling user (the fresh-system case,
where it is root-owned or absent), read-only commands — including
dry-run plans and `makecache` — cache the same metadata under the
per-user cache (`$XDG_CACHE_HOME/nawa/remote/<key>`, else
`~/.cache/nawa/remote/<key>`) instead, announcing the fallback on
stderr. Verification is identical in both locations (index signature,
freshness/rollback marker, group-catalog digest, archive digests);
only the storage location changes. Mutations keep using the system
cache, and a root process never reads the user-writable cache, so a
privileged apply cannot consume metadata planted by a less-privileged
user.

The same applies to the recipe tree. The configured tree
(`/usr/share/nawa/recipes`) is installed only by privileged
`nawa sync` and ships in no package, so on a fresh system it is
absent. Read-only commands that need recipes — `search`, `info`,
`outdated` (recipes source), `why --tree`, `deps`, `recipe check`
and dry-run `install`/`update`/`group install`/`autoremove` plans —
then fetch the signed `[recipes]` bundle from the configured
repository (index signature and bundle sha256 verified exactly as
`sync` verifies them) and extract it into a cache keyed by bundle
revision: `<root>/var/cache/nawa/recipes/<key>/<rev>-<sha16>` when
the system cache is writable, else the per-user cache
(`$XDG_CACHE_HOME/nawa/recipes/<key>/…`), announced on stderr. A new
bundle revision replaces the cached tree; `nawa clean metadata`
sweeps both caches. Offline, an already-cached tree is served;
offline with no cache fails with an error naming offline mode and
`nawa sync`, never a bare "recipe not found" for a package the
repository has. Shell completion and `revdep` suggestions use only
an already-cached tree and never fetch. Privileged applies and
source builds (`install`/`update`/`group install` without
`--dry-run`, `build`, `fetch`, `autoremove` without `--dry-run`)
never read the per-user recipes cache and do not auto-sync: binary
repository installs work with no tree at all, and anything that
needs recipes fails honestly, naming `nawa sync`, until the system
tree is installed. A root process never reads the per-user recipes
cache either. `nawa sync` itself is unchanged.

Mutations write the system root, so a GUI runs them through
`pkexec`. The shipped policy file
`dist/polkit/org.faseela.nawa.policy` (install to
`/usr/share/polkit-1/actions/org.faseela.nawa.policy`) defines one
action per verb — `org.faseela.nawa.install`, `.remove`, `.upgrade`,
`.sync`, plus `.manage` as the fallback for other invocations — each
requiring admin authentication (`auth_admin_keep` for the active
session), so the prompt names the operation:

```sh
pkexec /usr/bin/nawa install --from-repo --yes curl
pkexec /usr/bin/nawa remove --yes curl
pkexec /usr/bin/nawa upgrade --yes
pkexec /usr/bin/nawa sync
```

The actions match on `org.freedesktop.policykit.exec.path` =
`/usr/bin/nawa` (plus `exec.argv1` for the verb). If the package
installs the binary elsewhere, adjust the annotations or pkexec falls
back to the generic `org.freedesktop.policykit.exec` action.

## Not yet in the machine API

- Structured progress events (JSON Lines). For now, parse the
  `[n/total]` progress lines on stderr.
- `--json` for `history`, `repolist`, `autoremove`, `why`, `deps`,
  `files`, `owner`, `config show`. (`revdep --json` predates this
  document and keeps its own shape; its failures now use the JSON
  error document like everything else.)
- Store metadata (description, homepage, icon, screenshots,
  categories beyond the recipe directory): the recipe/index schema
  does not carry it yet.
