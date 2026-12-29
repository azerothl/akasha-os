#!/usr/bin/env bash
# build-preview-macos.sh — assemble Akasha OS Preview (macOS Apple Silicon + Metal)
# Must run on an arm64 Mac (Apple Silicon). Intel Mac is not supported.
# GGUF optional (SKIP_MODELS=1) — downloaded on first run.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
is_optional_module() {
  [ -n "${AOS_MODULE_PACK_RELEASE_TAG:-}" ] &&
    [[ ",${AOS_OPTIONAL_MODULES:-}," == *",$1,"* ]]
}
VERSION="${VERSION:-$(tr -d '[:space:]' < "${ROOT}/VERSION" 2>/dev/null || echo 0.19.0)}"
OUT="${OUT:-${ROOT}/dist/AgentOS-Preview-${VERSION}-macos-arm64}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT}/target}"

SKIP_BUILD="${SKIP_BUILD:-0}"
SKIP_MODELS="${SKIP_MODELS:-0}"
PREVIEW_PROFILE="${AOS_PREVIEW_PROFILE:-standard}"
. "${ROOT}/packaging/release-cost.sh"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "ERROR: build-preview-macos.sh must run on macOS" >&2
  exit 1
fi
if [ "$(uname -m)" != "arm64" ]; then
  echo "ERROR: Apple Silicon (arm64) required — Intel Mac is not a Preview target" >&2
  exit 1
fi

# GNU du -sb is unavailable on stock macOS (EX_USAGE / exit 64).
dir_size_bytes() {
  local d="$1"
  if du -sb "$d" >/dev/null 2>&1; then
    du -sb "$d" | awk '{print $1}'
  else
    du -sk "$d" | awk '{print $1 * 1024}'
  fi
}

copy_tree() {
  local src="$1"
  local dst="$2"
  echo "cp -a ${src} ${dst}"
  cp -a "$src" "$dst"
}

sha256_file() {
  shasum -a 256 "$1" | awk '{print $1}'
}

sync_module_wasm() {
  local module="$1"
  local wasm="$2"
  local package="${ROOT}/share/modules/${module}.aospkg"
  local manifest="${package}/manifest.yaml"
  local catalogue="${ROOT}/share/modules/catalogue.yaml"
  local hash tmp
  if [ ! -f "${wasm}" ] || [ ! -f "${manifest}" ] || [ ! -f "${catalogue}" ]; then
    echo "ERROR: cannot sync freshly built ${module} package" >&2
    exit 1
  fi
  cp -f "${wasm}" "${package}/module.wasm"
  hash="$(sha256_file "${package}/module.wasm")"
  tmp="${manifest}.tmp"
  sed -E "s/^hash:[[:space:]].*$/hash: ${hash}/" "${manifest}" > "${tmp}"
  mv -f "${tmp}" "${manifest}"
  perl -i -0pe "s/(  - name: ${module}\n(?:    .*\n)*?    hash: )sha256:[a-f0-9]+/\${1}sha256:${hash}/" "${catalogue}"
  echo "  synced ${module} (hash ${hash})"
}

if [ "$SKIP_BUILD" != "1" ]; then
  aos_release_cost_start "native-build"
  echo "== cargo build --release (aos-auditd sans llama) =="
  cargo build --release -p aos-auditd

  echo "== cargo build --release (Metal) =="
  cargo build --release -p aos-session -p aos-serverd -p aos-ipc -p aos-agent \
    -p aos-capkd -p aos-ui-egui -p aos-bridge -p aos-mcp
  cargo build --release -p aos-model --no-default-features --features metal
  cargo build --release -p aos-platform --no-default-features --features embeddings,metal

  aos_release_cost_end
  aos_release_cost_start "module-pack-restore"
  python3 "${ROOT}/packaging/module_pack_reuse.py"
  aos_release_cost_end
  module_was_restored() { grep -qxF "$1" "${ROOT}/dist/module-reuse/restored.txt"; }
  aos_release_cost_start "wasm-modules"
  aos_release_cost_start "wasm-build"
  echo "== notes module =="
  if [ -f "${ROOT}/modules/build-canvas.sh" ] && ! module_was_restored canvas; then
    echo "== canvas module =="
    "${ROOT}/modules/build-canvas.sh"
  fi
  if [ -f "${ROOT}/modules/build-create.sh" ] && ! module_was_restored create; then
    echo "== create module =="
    "${ROOT}/modules/build-create.sh"
  fi
  # Rebuild illustration-studio so catalogue hash/caps match packaged wasm (E10).
  if [ -f "${ROOT}/modules/build-illustration-studio.sh" ] && ! module_was_restored illustration-studio; then
    echo "== illustration-studio module =="
    "${ROOT}/modules/build-illustration-studio.sh"
  fi
  if ! module_was_restored notes; then
    env -u RUSTFLAGS \
      cargo build --manifest-path "${ROOT}/modules/notes/Cargo.toml" \
      --target wasm32-unknown-unknown --release --locked
    mkdir -p "${ROOT}/modules/notes.aospkg/ui" "${ROOT}/modules/notes.aospkg/schemas"
    WASM_SRC=""
    for cand in \
      "${CARGO_TARGET_DIR}/wasm32-unknown-unknown/release/module_notes.wasm" \
      "${ROOT}/target/wasm32-unknown-unknown/release/module_notes.wasm"
    do
      if [ -f "${cand}" ]; then WASM_SRC="${cand}"; break; fi
    done
    if [ -z "${WASM_SRC}" ]; then
      echo "ERROR: module_notes.wasm introuvable" >&2
      exit 1
    fi
    cp -f "${WASM_SRC}" "${ROOT}/modules/notes.aospkg/module.wasm"
    cat > "${ROOT}/modules/notes.aospkg/manifest.yaml" <<'EOF'
name: notes
version: 0.1.0
hash: "ci"
permissions:
  required_caps: []
tools: []
ui:
  entry: ui/index.html
  mode: declarative_ui
min_os_api: 1
EOF
    sync_module_wasm "notes" "${WASM_SRC}"

  fi
  if ! module_was_restored tasks; then
    echo "== tasks module =="
    if [ "${PREVIEW_PROFILE}" != "minimal" ] || [ -n "${AOS_MODULE_PACK_RELEASE_TAG:-}" ]; then
      if [ -f "${ROOT}/modules/build-tasks.sh" ]; then
        "${ROOT}/modules/build-tasks.sh"
      else
        echo "ERROR: modules/build-tasks.sh required" >&2
        exit 1
      fi
      sync_module_wasm "tasks" "${ROOT}/modules/tasks.aospkg/module.wasm"
    else
      echo "  skip tasks (minimal profile)"
    fi

  fi
  if [ -f "${ROOT}/modules/ext-rt/Cargo.toml" ] && ! module_was_restored ext-rt; then
    echo "== ext-rt wasm =="
    env -u RUSTFLAGS \
      cargo build --manifest-path "${ROOT}/modules/ext-rt/Cargo.toml" \
      --target wasm32-unknown-unknown --release --locked
    WASM_EXT=""
    for cand in \
      "${CARGO_TARGET_DIR}/wasm32-unknown-unknown/release/module_ext_rt.wasm" \
      "${ROOT}/target/wasm32-unknown-unknown/release/module_ext_rt.wasm"
    do
      if [ -f "${cand}" ]; then WASM_EXT="${cand}"; break; fi
    done
    if [ -z "${WASM_EXT}" ]; then
      echo "ERROR: module_ext_rt.wasm introuvable" >&2
      exit 1
    fi
    sync_module_wasm "ext-rt" "${WASM_EXT}"
  fi
  aos_release_cost_end
  if [ -n "${AOS_MODULE_PACK_RELEASE_TAG:-}" ]; then
    aos_release_cost_start "module-pack-archives"
    python3 "${ROOT}/packaging/module_pack_release.py"
    aos_release_cost_end
  fi
  echo "== refresh bundled catalogue signature =="
  (cd "${ROOT}" && UPDATE_CATALOGUE=1 cargo test -p aos-platform --no-default-features \
    catalogue::tests::committed_catalogue_signature_matches -- --nocapture)
  python3 "${ROOT}/packaging/module_pack_release.py" --export-index
  aos_release_cost_end
fi

aos_release_cost_start "package-assembly"
mkdir -p "${OUT}/bin" "${OUT}/etc" "${OUT}/share/models" \
  "${OUT}/share/models/lora" "${OUT}/share/models/vae" "${OUT}/share/models/styles" "${OUT}/share/models/upscale" \
  "${OUT}/share/modules" "${OUT}/share/skills" \
  "${OUT}/data/models" "${OUT}/var" "${OUT}/docs"

PREVIEW_BINS=(
  aos-session aos-serverd aos-busd aos-modeld aos-agentd aos-agent-worker
  aos-platformd aos-capkd aos-auditd aos-ui-egui aos-bridged aos-mcpd
)

for b in "${PREVIEW_BINS[@]}"; do
  src="${CARGO_TARGET_DIR}/release/${b}"
  if [ ! -f "${src}" ]; then
    echo "ERROR: missing release binary ${src} (cargo build aos-ipc for aos-busd?)" >&2
    exit 1
  fi
  echo "cp -f ${src} ${OUT}/bin/"
  cp -f "${src}" "${OUT}/bin/"
done

echo "== cargo build --release (aos-modeld-cpu, no Metal) =="
if [ "$SKIP_BUILD" != "1" ]; then aos_release_cost_start "native-cpu-companion"; fi
cargo build --release -p aos-model --no-default-features
cpu_src="${CARGO_TARGET_DIR}/release/aos-modeld"
if [ ! -f "${cpu_src}" ]; then
  echo "ERROR: missing ${cpu_src} after CPU modeld build" >&2
  exit 1
fi
echo "cp -f ${cpu_src} ${OUT}/bin/aos-modeld-cpu"
cp -f "${cpu_src}" "${OUT}/bin/aos-modeld-cpu"
chmod +x "${OUT}/bin/aos-modeld-cpu"
if [ "$SKIP_BUILD" != "1" ]; then aos_release_cost_end; fi

cp -f "${ROOT}/data/models/catalog.yaml" "${OUT}/data/models/"
cp -f "${ROOT}/VERSION" "${OUT}/VERSION"
cp -f "${ROOT}/share/models/manifest.json" "${OUT}/share/models/manifest.json"
if [ -d "${ROOT}/share/icons" ]; then
  mkdir -p "${OUT}/share/icons"
  cp -f "${ROOT}/share/icons/"* "${OUT}/share/icons/"
fi
if [ -f "${ROOT}/share/models/catalog-offerings.json" ]; then
  cp -f "${ROOT}/share/models/catalog-offerings.json" "${OUT}/share/models/catalog-offerings.json"
fi

for pkg in notes ext-rt canvas create illustration-studio; do
  if is_optional_module "${pkg}"; then
    rm -rf "${OUT:?}/share/modules/${pkg}.aospkg"
    echo "  ${pkg} is an external optional pack"
    continue
  fi
  for base in "${ROOT}/share/modules/${pkg}.aospkg" "${ROOT}/modules/${pkg}.aospkg"; do
    if [ -d "${base}" ]; then
      rm -rf "${OUT}/share/modules/${pkg}.aospkg"
      copy_tree "${base}" "${OUT}/share/modules/${pkg}.aospkg"
      break
    fi
  done
done
if ! is_optional_module illustration-studio && [ ! -d "${OUT}/share/modules/illustration-studio.aospkg" ]; then
  echo "ERROR: illustration-studio.aospkg absent — run modules/build-illustration-studio.sh" >&2
  exit 1
fi
if ! is_optional_module illustration-studio; then
  for rel in manifest.yaml module.wasm ui/index.json; do
    if [ ! -s "${OUT}/share/modules/illustration-studio.aospkg/${rel}" ]; then
      echo "ERROR: illustration-studio.aospkg incomplete — missing ${rel}" >&2
      exit 1
    fi
  done
fi
if [ "${PREVIEW_PROFILE}" != "minimal" ] || [ -n "${AOS_MODULE_PACK_RELEASE_TAG:-}" ]; then
  for base in "${ROOT}/share/modules/tasks.aospkg" "${ROOT}/modules/tasks.aospkg"; do
    if [ -d "${base}" ]; then
      rm -rf "${OUT}/share/modules/tasks.aospkg"
      copy_tree "${base}" "${OUT}/share/modules/tasks.aospkg"
      break
    fi
  done
fi

if [ -d "${ROOT}/share/assets/illustration" ]; then
  rm -rf "${OUT}/share/assets/illustration"
  mkdir -p "${OUT}/share/assets"
  copy_tree "${ROOT}/share/assets/illustration" "${OUT}/share/assets/illustration"
else
  echo "WARN: share/assets/illustration absent" >&2
fi

if [ -d "${ROOT}/share/illustration-renderer-pack" ]; then
  rm -rf "${OUT}/share/illustration-renderer-pack"
  mkdir -p "${OUT}/share"
  copy_tree "${ROOT}/share/illustration-renderer-pack" "${OUT}/share/illustration-renderer-pack"
else
  echo "WARN: share/illustration-renderer-pack absent (Blender beauty stays mock)" >&2
fi

for cat in catalogue.yaml catalogue.yaml.sig catalogue.pub; do
  src="${ROOT}/share/modules/${cat}"
  if [ ! -f "${src}" ]; then
    echo "ERROR: missing ${src} (E10 catalogue)" >&2
    exit 1
  fi
  cp -f "${src}" "${OUT}/share/modules/${cat}"
done

mkdir -p "${OUT}/share"
echo "profile: ${PREVIEW_PROFILE}" > "${OUT}/share/preview-profile.yaml"

if [ -d "${ROOT}/skills" ]; then
  copy_tree "${ROOT}/skills/." "${OUT}/share/skills/"
fi

mkdir -p "${OUT}/share/mcp"
if [ -f "${ROOT}/share/mcp/servers.yaml.example" ]; then
  cp -f "${ROOT}/share/mcp/servers.yaml.example" "${OUT}/share/mcp/servers.yaml.example"
else
  cat > "${OUT}/share/mcp/servers.yaml.example" <<'EOF'
# MCP servers (stdio). Copy to var/mcp/servers.yaml and adapt.
servers: {}
EOF
fi
if [ -f "${ROOT}/share/mcp/akasha-mcp.example.json" ]; then
  cp -f "${ROOT}/share/mcp/akasha-mcp.example.json" "${OUT}/share/mcp/akasha-mcp.example.json"
fi

if [ "$SKIP_MODELS" != "1" ]; then
  for m in qwen2.5-3b-instruct-q4_k_m.gguf qwen2.5-0.5b-instruct-q4_k_m.gguf; do
    if [ -f "${ROOT}/tools/models/${m}" ]; then
      cp -f "${ROOT}/tools/models/${m}" "${OUT}/share/models/"
    else
      echo "WARN: GGUF manquant (OK en CI) tools/models/${m}" >&2
    fi
  done
fi

cp -f "${ROOT}/docs/INSTALL.md" "${OUT}/INSTALL.md" 2>/dev/null || true
cp -f "${ROOT}/docs/TESTER.md" "${OUT}/TESTER.md" 2>/dev/null || true
cp -f "${ROOT}/docs/FIRST-RUN.md" "${OUT}/FIRST-RUN.md" 2>/dev/null || true
mkdir -p "${OUT}/docs"
cp -f "${ROOT}/docs/INSTALL.md" "${OUT}/docs/INSTALL.md" 2>/dev/null || true
cp -f "${ROOT}/docs/FIRST-RUN.md" "${OUT}/docs/FIRST-RUN.md" 2>/dev/null || true
cp -f "${ROOT}/docs/STATUS.md" "${OUT}/docs/STATUS.md" 2>/dev/null || true
cp -f "${ROOT}/docs/FEATURES.md" "${OUT}/docs/FEATURES.md" 2>/dev/null || true
cp -f "${ROOT}/docs/mcp-server.md" "${OUT}/docs/mcp-server.md" 2>/dev/null || true
cp -f "${ROOT}/docs/harness.md" "${OUT}/docs/harness.md" 2>/dev/null || true
cp -f "${ROOT}/docs/I18N.md" "${OUT}/docs/I18N.md" 2>/dev/null || true
cp -f "${ROOT}/docs/write-a-skill.md" "${OUT}/docs/write-a-skill.md" 2>/dev/null || true
cp -f "${ROOT}/docs/write-a-module.md" "${OUT}/docs/write-a-module.md" 2>/dev/null || true
if [ -d "${ROOT}/docs/fr" ]; then
  mkdir -p "${OUT}/docs/fr"
  copy_tree "${ROOT}/docs/fr/." "${OUT}/docs/fr/"
fi
cp -f "${ROOT}/LICENSE" "${OUT}/" 2>/dev/null || true
cp -f "${ROOT}/LICENSE-APACHE" "${OUT}/" 2>/dev/null || true
cp -f "${ROOT}/LICENSE-MIT" "${OUT}/" 2>/dev/null || true
cp -f "${ROOT}/NOTICE" "${OUT}/" 2>/dev/null || true
cp -f "${ROOT}/LICENSE-COMMERCIAL.md" "${OUT}/" 2>/dev/null || true
cp -f "$(dirname "$0")/install-macos.sh" "${OUT}/install.sh"
# P21.5 opt-in LaunchAgent wrappers (default install does not enable).
mkdir -p "${OUT}/services"
cp -f "$(dirname "$0")/services/com.azerothl.aos-serverd.plist" "${OUT}/services/"
cp -f "$(dirname "$0")/install-macos-service.sh" "${OUT}/install-macos-service.sh"
cp -f "$(dirname "$0")/uninstall-macos-service.sh" "${OUT}/uninstall-macos-service.sh"
echo "chmod +x ${OUT}/bin/* ${OUT}/install.sh (+ service scripts)"
chmod +x "${OUT}/bin/"* "${OUT}/install.sh" \
  "${OUT}/install-macos-service.sh" "${OUT}/uninstall-macos-service.sh"

cat > "${OUT}/README.txt" <<EOF
Akasha OS Preview ${VERSION} (macOS Apple Silicon + Metal)

1. Prérequis : Mac Apple Silicon (arm64), ~8 Go disque libre
2. ./install.sh
   Données stables : ~/.local/share/agentos-preview
   Lancer bin/aos-session depuis cette archive synchronise aussi vers ce préfixe.
3. Premier lancement : télécharge les modèles si besoin, puis le tutoriel
4. Agents agentic : skills (share/skills), MCP client (var/mcp/servers.yaml), CLI externes / Runtime (docs/harness.md), aos-mcpd optionnel (docs/mcp-server.md)
5. Voir FIRST-RUN.md, INSTALL.md, TESTER.md, docs/FEATURES.md (et docs/fr/ pour le français)

Build non signé : si macOS bloque l'ouverture, install.sh exécute xattr -cr sur bin/.
EOF

echo "== package prêt : ${OUT} =="
aos_release_cost_end
du -sh "${OUT}"
MAX_BYTES=$((2 * 1024 * 1024 * 1024 - 1))
TREE_BYTES="$(dir_size_bytes "${OUT}")"
echo "taille arbre: ${TREE_BYTES} bytes (limite release ${MAX_BYTES})"
if [ "${TREE_BYTES}" -ge "${MAX_BYTES}" ]; then
  echo "ERROR: package exceeds GitHub Release 2 GiB asset limit" >&2
  exit 1
fi

ZIP_PATH="${ROOT}/dist/AgentOS-Preview-${VERSION}-macos-arm64.zip"
if [ ! -d "${OUT}" ]; then
  echo "ERROR: package directory missing: ${OUT}" >&2
  exit 1
fi
rm -f "${ZIP_PATH}"
echo "== ditto -c -k --keepParent ${OUT} ${ZIP_PATH} =="
_AOS_ARCHIVE_START="$SECONDS"
ditto -c -k --keepParent "${OUT}" "${ZIP_PATH}"
if [ -n "${AOS_RELEASE_COST_TIMINGS:-}" ]; then
  mkdir -p "$(dirname "$AOS_RELEASE_COST_TIMINGS")"
  printf 'archive-compression\t%s\n' "$(((SECONDS - _AOS_ARCHIVE_START) * 1000))" \
    >> "$AOS_RELEASE_COST_TIMINGS"
fi
ls -lh "${ZIP_PATH}"
