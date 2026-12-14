# Akasha OS

<p align="center">
  <img src="branding/logo/logo.svg" width="96" height="96" alt="Akasha OS">
</p>

**Language:** English | [Français](docs/fr/README.md)

**Site:** [azerothl.github.io/akasha-os](https://azerothl.github.io/akasha-os/)

**Agent-native operating system** — capability-based security, semantic IPC,
first-class GPU, offline-first. Preview builds run on Windows/Linux (NVIDIA or
CPU) and macOS Apple Silicon; a seL4 bare-metal track is separate.

<p align="center">
  <img src="branding/logo/tracks.svg" width="480" alt="MEMORY, CAPS, GPU, AGENTS">
</p>

> Preview 0.19.0 is an installable host app for testers (Windows/Linux and
> macOS on Apple Silicon; NVIDIA is optional on Windows/Linux because the
> same zip includes a CPU path).
>
> The [interactive seL4 guest](vm/sel4/AGENT.md) is a separate experimental
> target. It boots in QEMU and reconciles amounts with operator approval.

## Why Akasha OS

Most agent stacks are apps on top of a general-purpose OS. Akasha OS treats
agents, models, tools, and memory as **first-class system services** with
explicit capabilities, audit, and policy — so autonomy stays bounded and
observable.

## Preview features

Full catalogue: [docs/FEATURES.md](docs/FEATURES.md).

| Area | What you get |
|------|----------------|
| Chat / Sessions | Parallel persisted conversations; search, pin, reversible archive; slash commands (`/image`, `/speak`); per-session model |
| Memory | Long-term facts; memory-first agent bootstrap |
| Notes | Human + agent-authored notes (WASM); resyncs on boot after an update |
| Tasks | Dual-surface tasks module + Tasks tab |
| Agents | Goal loop, skills, tools, MCP (client + optional `aos-mcpd`), External CLIs / Advanced Runtime (Codex / Claude / Grok), scheduler; transparency timeline and Markdown trace export |
| Caps | List / revoke capabilities in UI |
| Models | Hardware-aware packs (incl. CPU); retryable failed loads; prefix-cache/speculation controls; optional image/TTS packs; live TTFT / tok/s / VRAM metrics |
| Canvas | Layered vector drawing, grid and snapping, PNG/SVG/JSON export, agent scene checks and global geometry validation |
| Illustration Studio | Experimental DeclUI module (local catalogue): SceneGraph edit → stub/CPU beauty; wgpu ≠ Blender; see [FEATURES §4c](docs/FEATURES.md#4c-illustration-studio-experimental-module); product spec **Draft v0.1** [in module](modules/illustration-studio/docs/akasha-illustration-studio-spec.md) |
| Providers | OpenAI-compat cloud + loopback (Ollama / vLLM / LM Studio); keys in the vault |
| Network | Opt-in search + `web.browse` (no JS) + fetch; JS/SPA pages via optional browser MCP |
| Settings | Language, theme, density, trust, routing, gpu/cpu/auto, agent defaults, search engine |
| Feedback | Local report + GitHub issue on this repo |
| Troubleshoot | In-app diagnostics; GitHub report when findings exist |
| Updates | Non-destructive overlays from GitHub Releases |

## Requirements

- Windows 10/11 x64 **or** Linux x64 **or** macOS on Apple Silicon (not Intel Mac)
- NVIDIA GPU + recent driver (`nvidia-smi -L`) on Windows/Linux **or** CPU-only mode (slower)
- ~8 GB free disk recommended (binaries + GGUF models downloaded on first run)

macOS builds are unsigned — expect Gatekeeper after download; run `install.sh`.

## Quick start

1. Download the latest zip/tar.gz from
   [GitHub Releases](https://github.com/azerothl/akasha-os/releases).
2. Run `install.ps1` (Windows) or `./install.sh` (Linux).
3. Launch **Akasha OS Preview** — first run downloads models if needed, then
   opens the in-app tutorial.

See [docs/INSTALL.md](docs/INSTALL.md) and [docs/FIRST-RUN.md](docs/FIRST-RUN.md).
Cohort protocol: [docs/TESTER.md](docs/TESTER.md) (15-minute path first).
Hangout: [docs/community.md](docs/community.md).

### Developers / build from source

Full steps (toolchain, package scripts, `AOS_HOME`): [INSTALL.md — Build from source](docs/INSTALL.md#build-from-source).

```powershell
cargo test --workspace
.\packaging\build-preview.ps1 -SkipModels -RequireCuda
$env:AOS_HOME = (Resolve-Path .)
cargo run -p aos-session --release
.\demo\run-demo.ps1 -Gate p4
```

## Documentation

| Doc | Description |
|-----|-------------|
| [docs/STATUS.md](docs/STATUS.md) | **Project status** (phases & gates) |
| [docs/FEATURES.md](docs/FEATURES.md) | **Shipped Preview features** |
| [docs/harness.md](docs/harness.md) | External coding CLIs (`harness.run` / Runtime) |
| [docs/coding-mcp.md](docs/coding-mcp.md) | Codex, ZCode and Claude Code: one brief and one review-only proposal over stdio |
| [docs/mcp-server.md](docs/mcp-server.md) | Optional `aos-mcpd` — IDEs → Akasha |
| [docs/INSTALL.md](docs/INSTALL.md) | Install, updates, build from source |
| [docs/PRODUCT.md](docs/PRODUCT.md) | Product brief (Impeccable) |
| [docs/FIRST-RUN.md](docs/FIRST-RUN.md) | First-run guide |
| [docs/functional-specs.md](docs/functional-specs.md) | Functional requirements |
| [docs/technical-specs.md](docs/technical-specs.md) | Architecture & APIs |
| [docs/architecture.md](docs/architecture.md) | Interactive host architecture map (update each release) |
| [docs/lan-cluster.md](docs/lan-cluster.md) | Configure and validate the experimental LAN cluster |
| [docs/illustration-studio-caps.md](docs/illustration-studio-caps.md) | Illustration Studio caps + honesty (edit ≠ beauty, Blender GPL pack) |
| [modules/illustration-studio/docs/akasha-illustration-studio-spec.md](modules/illustration-studio/docs/akasha-illustration-studio-spec.md) | Illustration Studio product spec (**Draft v0.1**) |
| [docs/development-plan.md](docs/development-plan.md) | Phase plan |
| [docs/vision.md](docs/vision.md) | Product vision |
| [docs/competitive-landscape.md](docs/competitive-landscape.md) | Agentic OS landscape vs Akasha OS |
| [docs/evolution-roadmap.md](docs/evolution-roadmap.md) | Post-landscape evolution priorities (E1–E15) |
| [docs/I18N.md](docs/I18N.md) | Language layout (EN / FR) |
| [docs/community.md](docs/community.md) | Preview cohort hangout (Discussions; 3 Win + 1 Linux + 1 Mac) |
| [docs/write-a-skill.md](docs/write-a-skill.md) | Ten-minute skill guide (MIT, `var/skills/`) |
| [docs/write-a-module.md](docs/write-a-module.md) | First module without cargo (scaffold / caps) |
| [CONTRIBUTING.md](CONTRIBUTING.md) | How to test, discuss, and (if you PR) license terms |

French mirrors live under [`docs/fr/`](docs/fr/).

## Licence

**Host OS — dual licensing.**

- **AGPL-3.0-only** ([`LICENSE`](LICENSE)) — free use/modify/distribute,
  including commercially, if you honor AGPL (source available, including
  network use). Keep [`NOTICE`](NOTICE) and credit
  [Akasha OS](https://github.com/azerothl/akasha-os).
- **Commercial license** ([`LICENSE-COMMERCIAL.md`](LICENSE-COMMERCIAL.md)) —
  proprietary forks / closed SaaS. Attribution + royalty. Contact:
  loic.peaudecerf@proton.me.

**Guest extensions** ([ADR 0006](adr/0006-license-split.md)) — no commercial
grant:

- WASM SDK and first-party modules (`modules/`) — **Apache-2.0**
  ([`LICENSE-APACHE`](LICENSE-APACHE))
- Shipped skills and [`community/`](community/README.md) — **MIT**
  ([`LICENSE-MIT`](LICENSE-MIT)) by default

The **Akasha OS** trademark is reserved.

## Status

Preview cohort (PC) is in progress. Gate: **3 Windows + 1 Linux + 1 macOS
Apple Silicon** on the 15-minute path. Full tables:
**[docs/STATUS.md](docs/STATUS.md)**.
