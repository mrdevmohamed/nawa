# System Intelligence Architecture

**Status:** Accepted direction; implementation in progress
**Decision date:** 2026-11-18
**Canonical implementation tracker:** `docs/implementation-progress.md`
**Architecture baseline:** Feature-Oriented Hexagonal Architecture with Functional Core / Imperative Shell

> **2026-12-09:** this document was `system-intelligence-and-migrations.md`.
> The migration subsystem and the SystemPlan layer were removed in full
> (migration was never shipped — production apply always refused), so §§6–7
> are marked removed and the migration passages elsewhere are gone. The
> shared system-intelligence platform in §§1–5 and §8–§11 survives
> unchanged in intent. Section numbers are kept stable so existing
> in-code (§4.3, §4.5, §6, §6.3, §7, §8) references still resolve.

## 1. Product definition

System Intelligence is Nawa's system-aware decision and reconciliation layer. It observes a target system, interprets its installed and desired state, resolves package and provider choices against authenticated metadata, explains the resulting plan, and coordinates approved changes through Nawa's existing transaction machinery.

The platform must distinguish:
- facts observed from the live runtime;
- facts found in an offline target root;
- installed package and filesystem evidence;
- desired state declared by distribution and administrator profiles;
- repository metadata and its authentication provenance;
- inferences, unknowns, contradictions, and confidence.

Absence of evidence is not evidence of absence. A target profile is not proof of the running init. An installed provider is not proof that it is PID 1.

## 2. Architectural constraints

Keep the existing Feature-Oriented Hexagonal Architecture and Functional Core / Imperative Shell.

- **Domain:** pure models and deterministic decisions; no filesystem, process, network, CLI, or database access.
- **Application:** feature use cases and orchestration; depends on domain and declared ports.
- **Adapters:** filesystem, package database, repository, process observation, locks, snapshots, and transaction persistence.
- **Presentation:** CLI parsing and rendering; no policy decisions.

Do not start a second dependency solver, installer, transaction journal, lock manager, or generic shell-command migration framework. Reuse the existing package planner, authenticated repository path, installer, persistent lock, transaction history and write-ahead log.

A structural refactor is not a product milestone by itself. New abstractions must serve an implemented use case and have tests for their behavior.

## 3. Shared system model

### 3.1 Observation

The observation layer produces one immutable `ObservedSystem` snapshot per command. It must describe:

- selected target root and execution context;
- runtime PID 1 evidence, when attributable;
- installed provider candidates and their evidence;
- effective desired profile and source;
- package database observations;
- trust and repository availability;
- unresolved or contradictory facts.

Every fact must retain its source. Runtime observation is allowed only when the managed root is the current environment's root. For an offline root, host `/proc` must never be attributed to the target.

Observation is read-only. Planning must consume the same snapshot rather than independently re-reading selected system facts during one command.

### 3.2 Capabilities and providers

A capability is a normalized domain/identity pair, such as `init-system=systemd`. A provider is a package candidate that declares a capability in authenticated metadata.

Provider decisions must account for:
- metadata schema and provenance;
- whether metadata is authenticated;
- exclusivity and compatibility rules;
- ambiguity or conflicting declarations;
- desired profile policy;
- installed state and runtime evidence.

Unknown metadata remains Unknown. Legacy index entries without capability declarations must not be interpreted as declaring no capabilities.

The first supported capability domain is `init-system`. Do not claim support for service managers, network stacks, desktop environments, bootloaders, or other domains until their semantics, metadata, policies, and tests are specified.

### 3.3 Metadata chain

The provider declaration must remain consistent through the full trusted chain:

`recipe -> archive .PKGINFO -> signed repository index -> fetched metadata verification -> solver candidate`.

Index v4 remains the backward-compatible runtime-name/capability format. The
implemented signed v5 relation contract adds versioned runtime package-name
requirements, conflicts and explicit replacements to the *existing* shared
resolver. Missing v1-v4 relation metadata remains unknown. Versioned virtual
capabilities and source backtracking are not supported.

## 4. Unified planning

The system plan is a deterministic result over:
- one immutable observation snapshot;
- the effective target profile;
- installed package state;
- authenticated repository candidates;
- explicit policy and user intent.

The plan must explain:
1. what was observed and where each fact came from;
2. what is desired and which profile supplied it;
3. which provider was selected and why;
4. exact package actions and dependency ordering;
5. constraints, conflicts, and metadata trust;
6. unresolved facts and ambiguous choices;
7. boot, recovery, and compatibility risks;
8. what approval is required.

The planner is read-only. It must not change profiles, modify boot artifacts, or install packages.

A normal `install`, `update`, or `upgrade` must not silently switch the running init. An init-provider transition is not a package transaction and is not performed by Nawa.

## 5. Profiles and policy

Distribution defaults live in the distribution-owned profile path, currently:

`/usr/share/nawa/system-profile.toml`

Administrator overrides live in:

`/etc/nawa/system-profile.toml`

Profile schema 1 remains readable. Its legacy `[providers]` entries are
interpreted as required-provider shorthand; for example,
`init-system = "systemd"` means that the profile requires that exact provider.
The shorthand is retained for compatibility with existing Faseela images.

Schema 2 adds explicit provider constraints grouped by capability domain:

```toml
schema = 2

[policy.init-system]
required = ["systemd"]
preferred = []
forbidden = ["runit"]
```

The three policy classes have intentionally different semantics:

- **Required:** the exact provider must be selected. For the exclusive
  `init-system` role, at most one identity may be required. Missing,
  ambiguous, untrusted or unsatisfiable required providers leave the plan
  unresolved; Nawa must not substitute a different provider.
- **Preferred:** an ordered, advisory list. The order expresses preference,
  but it does not authorize an automatic package or init transition. If the
  preference is unavailable or not active, the plan explains the mismatch
  and leaves the decision to the administrator.
- **Forbidden:** provider identities that must not be selected. A forbidden
  active provider is reported as a policy violation. A prohibition by itself
  never chooses a replacement; a separate required target is needed before
  any provider change is considered.

Policy validation is strict. An identity cannot appear in more than one
classification for the same role; duplicates are rejected; and the exclusive
`init-system` role cannot require multiple providers. A role cannot combine
required and preferred constraints. Preferred order is preserved. Unknown
capability domains may be parsed and displayed, but remain non-actionable
until their own solver and compatibility semantics are specified.

Merge precedence is per capability domain. If an administrator override
declares `[policy.init-system]`, that complete policy replaces the
distribution's `init-system` policy; policies for other domains remain.
An explicitly empty domain table clears that domain's inherited policy.
A role omitted from the override inherits the distribution value. The
effective profile reports the source file for each policy domain and each
required provider. Invalid or unsupported schemas fail closed; there is no
fallback to guessed defaults.


## 6. Execution and reconciliation

> **Removed 2026-12-09** with the migration subsystem: this section
> specified the migration execution invariants (mutation gate, plan
> pinning, permit, write-ahead intent, coordinator). Approved package
> actions still run through Nawa's existing installer and transaction
> path, and the system-intelligence layer must not become a second
> package manager — but the migration-specific invariants no longer
> apply to anything in the tree.

## 7. Migration as a high-risk feature

> **Removed 2026-12-09** with the migration subsystem: this section
> specified the migration state machine, the durable record below
> `var/lib/nawa/migrations/`, the snapshot contract (§7.1) and
> post-boot verification/finalization (§7.2). None of it is implemented
> anymore; stale on-disk records are inert and should be deleted by hand.

## 8. Security boundaries

- Fail closed on corrupt, unreadable, unsupported, or ambiguous state.
- No generic `--force` path may override a safety refusal.
- Ordinary package hooks are not trusted as a system-service policy mechanism. Static recipe checks are not a shell sandbox.
- Never claim BIOS/UEFI acceptance without logs from a current ISO and a successful installed-disk boot in each firmware mode.

## 9. Delivery sequence

The sequence is dependency-driven; a later stage must not be marked complete merely because its type or adapter exists.

| Stage | Deliverable | Exit condition |
|---|---|---|
| A — Security foundation | *Removed with the migration subsystem* | — |
| B — Observation contract | One immutable observation snapshot with evidence/context/unknown handling | Live, container, chroot and offline-root tests pass without host-state leakage |
| C — Capability metadata | Trusted metadata chain and provider ambiguity rules | Recipe-to-index-to-solver provenance tests pass |
| D — Unified planning | Deterministic package/provider plan and explanations | Same inputs produce same plan; no writes; trust and unknowns are visible |
| E — Profiles and policy | Distribution/admin merge and explicit precedence | Invalid profile fails closed; each effective field reports provenance |
| F — Transaction integration | Existing installer, lock and WAL used by approved system actions | Interruption and reconciliation tests prove no unjournaled mutation |
| G — Migration recovery | *Removed with the migration subsystem* | — |
| H — Distribution acceptance | *Removed with the migration subsystem* | — |

## 10. Current implementation boundary (2026-12-09)

Implemented or substantially present:
- Feature-Oriented Hexagonal Architecture and Functional Core / Imperative Shell baseline;
- init-system observation, profile loading, capability metadata and provider explanation;
- schema-1 profile compatibility plus schema-2 required/preferred/forbidden provider policy parsing, validation, domain-level merge precedence and source provenance;
- source-aware package resolution for recipe and authenticated binary candidates on install/update, with a single mixed topological action order and cross-source dependency tests;
- explicit reporting for legacy repository metadata whose runtime dependency closure is unknown;
- read-only system status/profile/explain CLI;
- authenticated repository metadata chain (signed index v5 relations).

Removed 2026-12-09 with the migration subsystem:
- `system plan` and `system migrate` commands, the SystemPlan layer, migration records, boot snapshots, the mutation gate and the coordinator/approval path;
- the `upgrade` init-transition preview.

Still incomplete:
- a fully generic capability model beyond the init-system vertical slice;
- completion of the observation-to-policy-to-solver flow for capability domains beyond init-system;
- a complete schema-v5 package build-to-publisher pipeline, full declaration audit and matching signed archive set.

## 11. Definition of done

System Intelligence is complete only when a user can inspect the system, understand the evidence and uncertainty, preview a deterministic provider/package plan, see the trust and risk reasons, explicitly approve a permitted change, and have Nawa execute it through its existing transaction system with verified postconditions and recoverable interruption.
