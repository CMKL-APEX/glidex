---
name: glidex-dev
description: Change Glidex's code, specs or docs in this repository. Find the right spec and crate, set up a worktree, add an API operation, choose and run the tests, and prepare commits and pull requests. Use when fixing a bug, adding a feature, reviewing or writing a spec in the Glidex repository. To use or operate an installed Glidex, use glidex-user or glidex-admin.
---

# Developing Glidex

[AGENTS.md](../../../AGENTS.md) has the rules: secrets, deployment
details, what needs a go-ahead, checks, side-by-side sessions. Read it
first; it wins over this page. This page is the order to work in.

## 1. Find your place

```bash
git fetch origin main
gh pr list; gh issue list -l in-flight; git worktree list
```

- `spec/progress.md`: what is built and next, by area.
- The area's spec, `spec/<nn>-<area>.md`: its decisions and its status
  section.
- `docs/public/src/developer-guide/organization.md`: what each crate and
  module is.

If someone already has the work, stop and say so.

## 2. Start a worktree

```bash
git worktree add ../glidex-<topic> -b fix/<topic> origin/main
```

Branches: `spec/`, `feat/`, `fix/`, `docs/`, `refactor/`. Build there
with `-j2`, into its own `target/`.

## 3. Spec or code first

| Change | Start with |
|---|---|
| New behaviour, API or decision | The area's spec: decisions, tasks, open questions. The person steering settles open questions before code |
| Bug fix or refactor | A test that fails without the fix. No spec change unless documented behaviour changes |
| Docs | `docs/public/src/`, in the same PR as the behaviour |

Where things usually go:

| Part | Place |
|---|---|
| API messages and options | `crates/glidex-api/proto/glidex/` |
| Operations (one function for REST and RPC) | `crates/glidex-control-plane/src/service/` |
| REST routes | `crates/glidex-control-plane/src/api/mod.rs` |
| Controllers: VMs, disks, images, networks | `crates/glidex-control-plane/src/controller/` |
| Cluster: Raft, joining, what a node may write | `crates/glidex-control-plane/src/cluster/` |
| Host networking, privileged | `crates/glidex-netd/`, `crates/glidex-ovs/`, `crates/glidex-ovn/` |
| CLI | `crates/gxctl/` |
| Web UI | `crates/glidex-ui/ui/` (**bun, never npm**) |
| Code shared with hyperstor | the glidex-commons repository, pinned in `Cargo.toml` |

A new API operation touches most of these: follow *Adding an API
operation end to end* in
`docs/public/src/developer-guide/contributing.md`.

## 4. Things that catch people

- **More than one server acts.** A change that works on one host can race
  in a cluster: the server that takes a request, the leader and the VM's
  node may all see the same record. Decide from what the store has inside
  the write, not from a cached copy.
- **A write that changes nothing isn't replicated**, so it wakes nobody.
- **A node may write only its own records** (`check_status_write` in
  `cluster/sync.rs`). A new field a node writes needs a rule there.
- **Older servers are still in the cluster** during an upgrade. New
  stored formats wait for a feature level.
- **Proto changes are additive.** Commit the regenerated UI code.

## 5. Test while you work

```bash
cargo test -p glidex-control-plane --lib <test name>
cargo test -p glidex-control-plane --test cluster_tests <test name>
```

Show that a new test fails without the fix. Functional tests marked
`#[ignore]` need a real host, and a go-ahead to use it.

## 6. Finish

1. Run every command under *Checks before pushing* in `AGENTS.md` on
   every commit, with the extra ones for what you changed. CI doesn't run
   clippy.
2. Update the spec's status section, and its row in `spec/progress.md`
   when a milestone moves.
3. Commit: an imperative summary under about 72 characters, then what
   changed and why. PR: a summary, the tests and what they cover, what
   isn't done.
4. Report failures and skipped checks plainly. Rerun a failed CI `build`
   once; a second failure is real.
5. Merging needs a go-ahead. Afterwards delete the branch and worktree.
