# Phase PV — seL4 VM track (kernel scaffolding)

**Language:** English | [Français](../fr/phases/phase-vm-sel4.md)

## Goal

Per ADR 0001 and the plan (§PV): seL4 guest under QEMU **without GPU**,
replay the P4 gate, **in parallel with P5** (host GPU).

## Deliverables

| # | Deliverable | Status |
|---|-------------|--------|
| PV.1 | Microkit boot + capkd/auditd/gate | **passed** |
| PV.2 | `bus` PD (lookup + `cap.*` proxy) | **passed** |
| PV.3 | `aos-caps` `no_std` + `CapStore` in guest | **passed** |
| PV.4 | Bare-metal prep | deferred |

```powershell
.\demo\run-sel4-vm.ps1
```

Expected serial: `bus lookup cap.* OK` then `AOS_GATE_VM_PASS`.

The `capkd` PD is still Microkit C glue (`init` / `protected`);
mint / check / revoke run in `aos-caps::CapStore` via the
`aos-sel4-capkd` staticlib (`aarch64-unknown-none`).

The separate [agent profile](../../vm/sel4/AGENT.md) boots an interactive
console and runs a bounded reconciliation task over native protected calls.
It does not replace the hardware gate or port the entire Preview stack.

## Next

- Full Rust PDs (`sel4-microkit`), less C glue
- Full CBOR intents (beyond the `cap.*` subset)
- PV.4: same image on bare metal, then `AccelDevice` (P5.3)

## Internal integration versioning (Preview 0.10+)

| Channel | Tag | Product |
|---------|-----|---------|
| Public Preview | `v0.10.0` | Tester Win/Linux zips + `latest.json` via `preview-release.yml` |
| Internal seL4 | `sel4-pv-0.10.0` (never `v*`) | CI gate only — [`.github/workflows/sel4-vm-gate.yml`](../../.github/workflows/sel4-vm-gate.yml) |

The seL4 guest is **not** in the Preview zip. Cohort testers do not run QEMU.
Local: `.\demo\run-sel4-vm.ps1` (Windows + WSL) or `vm/sel4/run.sh` on Linux.
