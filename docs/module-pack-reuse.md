# Signed module pack reuse (#445 / #446)

This source candidate extends the already merged optional-pack installer and
publisher (#448/#449). Release builds can restore exact previously published
WASM archives before entering per-module build blocks. Native CUDA/llama.cpp
compilation is unaffected.

## Build modes

`AOS_MODULE_REUSE_MODE` or the manual release input `module_reuse_mode`:

| Mode | Behaviour |
|---|---|
| `off` | No release lookup; rebuild all packs. Local-script default. |
| `prefer` | Restore an exact matching signed artifact; rebuild changed/missing inputs. Workflow default, including the initial publication. |
| `require` | Every module must resolve to a signed compatible published pack; a miss aborts. |

All modes retain final manifest, catalogue and signature checks. A matching
but corrupt, unavailable or incompatible artifact is fatal even in `prefer`.
There is no substitution of a different input fingerprint. `require` is the
mode for auditing a release expected to reuse every module.

The workflow publishes six official module archives and a signed platform
index (`aos-module-catalogue-<platform>.yaml` plus `.sig`). Only the configured
optional modules (Canvas, Create and Illustration Studio in the release
workflow) are omitted from the base package. Notes, Tasks and ext-rt remain
bundled, while also receiving reusable archives.

## Inputs and validation

Fingerprint schema `aos-module-build-inputs/v2` covers guest sources and own
Cargo lockfile, SDK, source templates, build recipes, compiler/Cargo versions,
WASM target, relevant flags and host API. Illustration additionally includes
its host aos-scene dependency and workspace metadata. Independent guest
workspaces do not inherit the host lockfile: changing only the host release
version does not invalidate those packs. Guest builds use `--locked`.

Generated packages/WASM are excluded from the input key. Canvas's manifest
and UI are source templates; its generated hash field is normalized. Text
line endings and the compiler host line are normalized, but archives remain
platform-specific. All three runners can restore their previous release
archives; no claim is made that independently compiled WASM bytes match across
operating systems.

Restoration looks through the 30 most recent published releases. It verifies
the index against the locally pinned Ed25519 key, then platform, API and explicit
empty dependencies, input key, ZIP length/hash, safe bounded extraction,
manifest name/version/WASM hash and required UI. Traversal, symlinks, duplicate
paths, Windows device names and ambiguous paths are refused. ZIPs are bounded
to 64 MiB compressed, 128 MiB extracted, and 4,096 entries.

The previous build package is retained until staging validates. Restored ZIP
bytes are preserved without recompression. Final catalogue metadata is signed
and checked using the existing release path. Publishing refuses a same-name
artifact with different bytes. The Preview development catalogue key retains
its existing development trust scope; this is not a new production PKI.

`gh` needs release read access for index discovery. Downloads use public HTTPS
release URLs; the GitHub token is not forwarded to asset redirects. First-time
or changed-input builds must use `prefer`/`off`, publish their validated packs,
then a later identical-input run can use `require`.

## Evidence and measurement

`dist/module-reuse/report.json` records module, input key, restore/build
decision, source release, archive hash and lookup/restore time.
`restored.txt` controls the build skips. The release-cost JSON and Markdown
include those decisions alongside existing phase timings.

When a tag and optional modules are configured, the release-cost report
also records `module_packs`: the exact ZIP bytes, SHA-256, input fingerprint,
version and optional status of each of the six packs. Before writing the
report, the CLI verifies the exported index signature, compares that index
with the staged catalogue and the final archived catalogue, signature and
key, then matches every bundled module file to the verified pack. The
actual ZIPs must match the signed URLs, sizes and digests. It needs no
network access. `module_pack_verification_ms` is separate from the component
measurement overhead. Build-only runs ignore leftover ZIPs and report no
pack measurements.

Use only the optional rows when comparing the cost of downloading extra
capabilities. The other three packs are already bundled in the base. Pack
ZIPs are separate assets, not the standalone compression estimates in the
components table. A successful report is not proof of publication or installation.

Local contract tests cover actual signing, archive validation/restoration,
corruption, input invalidation and rollback on Windows and Ubuntu WSL. The
three-platform CI matrix runs these contracts after publication of this branch.
The local tests are **not** a measured full release comparison.

For acceptance, run a publication with new inputs, then an identical-input
`require` run on Windows/Linux/macOS. Compare native compilation, toolchain
installation, WASM build, restore/verification and packaging with
[the baseline](release-cost-baseline.md). No percentage or duration saving is
claimed before these runs. Optional WASM extraction also does not remove the
native engines or Illustration asset libraries from the core distribution.

The actual installer/cache tests validate a pack after reopening its cache and
reject invalid upgrades without replacing the previous version. Installed
UI/download/remove/data-retention evidence on all three platforms remains
necessary for #445; #434's real first-install cohort remains separate.

## Comparing two signed releases offline

Use two distinct full Preview releases with the same cache profile and
unchanged pack inputs. Use `module_reuse_mode=off` on the first run (or
`prefer` if all six decisions per platform are builds). Use `require` on
the second. Keep toolchains, release flags and host API fixed. A change to
the packaging scripts, host Cargo metadata used by Illustration Studio, or
other fingerprint inputs can invalidate this experiment. Change the Preview
`VERSION` and tag consistently. Verify the two published releases separately.

Use a fresh directory for each run. For example, from a checkout of this
repository with GitHub CLI access, set the run IDs and attempt numbers for
the two successful executions, then collect their artifacts and job metadata.

```bash
gh run download "$BUILD_ID" -p 'release-cost-*' -D evidence/build
gh run download "$REUSE_ID" -p 'release-cost-*' -D evidence/reuse
gh api "repos/{owner}/{repo}/actions/runs/$BUILD_ID/attempts/$BUILD_ATTEMPT/jobs?per_page=100" > evidence/build/jobs.json
gh api "repos/{owner}/{repo}/actions/runs/$REUSE_ID/attempts/$REUSE_ATTEMPT/jobs?per_page=100" > evidence/reuse/jobs.json
python packaging/compare_module_releases.py evidence/build evidence/reuse --require-timings > comparison.json
```

The comparator requires one JSON report per platform in each directory,
including `repository` and `module_pack_release_tag`. It checks all 18
restorations against the first tag, including input and ZIP digests, names,
versions, sizes and optional status. It reads previously verified measurements
offline. Keep the original artifacts as evidence of provenance.

The output includes per-platform base bytes, the cost of the three optional
downloads, and deltas computed as reuse minus build. Negative time deltas
mean less time in that phase. `wasm-build` covers the guest build blocks and
their local file preparation. The broader `wasm-modules` phase also includes
pack export and signing. The phases overlap, and platform jobs run in parallel.
Do not add them together. Bash timers have whole-second resolution.

The #444 column uses the recovered October 14 measurements for the same
platform and cache profile. Its phase durations retain the original rounding.
The cold Linux outer timers and phases introduced since #444 have no historical
value. Without `--require-timings`, missing setup or build durations appear
as `null` and in `missing_timings`. This supports checking restored bytes
without inferring a speedup. The comparison alone cannot establish publication,
first-run usability or successful installation.
