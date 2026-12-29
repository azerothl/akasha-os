#!/usr/bin/env bash
# build-preview.sh — assemble Akasha OS Preview (Linux x64 + CUDA)
# GGUF optionnels (SKIP_MODELS=1) — téléchargés au premier run.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
is_optional_module() {
  [ -n "${AOS_MODULE_PACK_RELEASE_TAG:-}" ] &&
    [[ ",${AOS_OPTIONAL_MODULES:-}," == *",$1,"* ]]
}
    VERSION="${VERSION:-$(tr -d '[:space:]' < "${ROOT}/VERSION" 2>/dev/null || echo 0.10.0)}"
CPU_ONLY="${CPU_ONLY:-0}"
if [ "$CPU_ONLY" = "1" ]; then
  OUT="${OUT:-${ROOT}/dist/AgentOS-Preview-${VERSION}-linux-x64-cpu}"
else
  OUT="${OUT:-${ROOT}/dist/AgentOS-Preview-${VERSION}-linux-x64}"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT}/target}"

SKIP_BUILD="${SKIP_BUILD:-0}"
SKIP_MODELS="${SKIP_MODELS:-0}"
REQUIRE_CUDA="${REQUIRE_CUDA:-0}"
PREVIEW_PROFILE="${AOS_PREVIEW_PROFILE:-standard}"
. "${ROOT}/packaging/release-cost.sh"

sha256_file() {
  local path="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${path}" | awk '{print $1}'
  else
    shasum -a 256 "${path}" | awk '{print $1}'
  fi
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
  # Separate cargo resolve so aos-auditd does not feature-unify llama/CUDA into
  # the audit binary (GitHub Release 2 GiB limit).
  echo "== cargo build --release (aos-auditd sans CUDA/llama) =="
  cargo build --release -p aos-auditd
  if [ "$CPU_ONLY" = "1" ]; then
    echo "== cargo build --release (CPU-only) =="
    cargo build --release -p aos-session -p aos-serverd -p aos-ipc -p aos-agent \
      -p aos-capkd -p aos-ui-egui -p aos-bridge -p aos-mcp
    cargo build --release -p aos-model --no-default-features
    cargo build --release -p aos-platform --no-default-features --features embeddings
  else
    # Separate resolve so aos-ui-egui does not feature-unify CUDA/llama from
    # aos-model (GitHub Release 2 GiB limit).
    echo "== cargo build --release (chrome bins sans aos-model) =="
    cargo build --release -p aos-session -p aos-serverd -p aos-ipc -p aos-agent \
      -p aos-capkd -p aos-ui-egui -p aos-bridge -p aos-mcp
    echo "== cargo build --release (aos-modeld CUDA/llama) =="
    cargo build --release -p aos-model
    # Build the preview's platform daemon without optional embeddings so Linux
    # release assets keep a single CUDA/llama-linked binary (aos-modeld) and stay
    # under GitHub's 2 GiB artifact limit.
    echo "== cargo build --release (aos-platformd sans embeddings) =="
    cargo build --release -p aos-platform --bin aos-platformd --no-default-features
  fi
  aos_release_cost_end
  aos_release_cost_start "module-pack-restore"
  python3 "${ROOT}/packaging/module_pack_reuse.py"
  aos_release_cost_end
  module_was_restored() { grep -qxF "$1" "${ROOT}/dist/module-reuse/restored.txt"; }
  aos_release_cost_start "wasm-modules"
  aos_release_cost_start "wasm-build"
  if ! module_was_restored notes; then
    echo "== notes module =="
    if command -v pwsh >/dev/null 2>&1; then
      pwsh -NoProfile -File "${ROOT}/modules/build-notes.ps1"
    else
      # Clear host-only linker flags for wasm (rust-lld rejects -fuse-ld=lld).
      env -u RUSTFLAGS -u CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS \
        cargo build --manifest-path "${ROOT}/modules/notes/Cargo.toml" \
        --target wasm32-unknown-unknown --release --locked
      mkdir -p "${ROOT}/modules/notes.aospkg/ui" "${ROOT}/modules/notes.aospkg/schemas"
      WASM_SRC=""
      for cand in \
        "${CARGO_TARGET_DIR}/wasm32-unknown-unknown/release/module_notes.wasm" \
        "${ROOT}/target/wasm32-unknown-unknown/release/module_notes.wasm" \
        "${ROOT}/modules/notes/target/wasm32-unknown-unknown/release/module_notes.wasm"
      do
        if [ -f "${cand}" ]; then WASM_SRC="${cand}"; break; fi
      done
      if [ -z "${WASM_SRC}" ]; then
        echo "ERROR: module_notes.wasm introuvable" >&2
        find "${ROOT}" -name 'module_notes.wasm' 2>/dev/null | head -n 20 >&2 || true
        exit 1
      fi
      cp -f "${WASM_SRC}" "${ROOT}/modules/notes.aospkg/module.wasm"
      echo "  wasm: ${WASM_SRC}"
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
    fi
    sync_module_wasm "notes" "${ROOT}/modules/notes.aospkg/module.wasm"
  fi
  if ! module_was_restored tasks; then
    echo "== tasks module =="
    if [ "${PREVIEW_PROFILE}" != "minimal" ] || [ -n "${AOS_MODULE_PACK_RELEASE_TAG:-}" ]; then
      if command -v pwsh >/dev/null 2>&1; then
        pwsh -NoProfile -File "${ROOT}/modules/build-tasks.ps1"
      elif [ -f "${ROOT}/modules/build-tasks.sh" ]; then
        "${ROOT}/modules/build-tasks.sh"
      else
        echo "ERROR: modules/build-tasks.ps1 or build-tasks.sh required" >&2
        exit 1
      fi
      sync_module_wasm "tasks" "${ROOT}/modules/tasks.aospkg/module.wasm"
    else
      echo "  skip tasks (minimal profile)"
    fi
  fi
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
  if ! module_was_restored ext-rt; then
    if [ -f "${ROOT}/modules/build-ext-rt.ps1" ] && command -v pwsh >/dev/null 2>&1; then
      echo "== ext-rt module =="
      pwsh -NoProfile -File "${ROOT}/modules/build-ext-rt.ps1"
      sync_module_wasm "ext-rt" "${ROOT}/modules/ext-rt.aospkg/module.wasm"
    elif [ -f "${ROOT}/modules/ext-rt/Cargo.toml" ]; then
      echo "== ext-rt wasm =="
      env -u RUSTFLAGS -u CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS \
        cargo build --manifest-path "${ROOT}/modules/ext-rt/Cargo.toml" \
        --target wasm32-unknown-unknown --release --locked
      WASM_EXT=""
      for cand in \
        "${CARGO_TARGET_DIR}/wasm32-unknown-unknown/release/module_ext_rt.wasm" \
        "${ROOT}/target/wasm32-unknown-unknown/release/module_ext_rt.wasm" \
        "${ROOT}/modules/ext-rt/target/wasm32-unknown-unknown/release/module_ext_rt.wasm"
      do
        if [ -f "${cand}" ]; then WASM_EXT="${cand}"; break; fi
      done
      if [ -z "${WASM_EXT}" ]; then
        echo "ERROR: module_ext_rt.wasm introuvable" >&2
        exit 1
      fi
      sync_module_wasm "ext-rt" "${WASM_EXT}"
    fi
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

for b in aos-session aos-serverd aos-busd aos-modeld aos-agentd aos-agent-worker \
         aos-platformd aos-capkd aos-auditd aos-ui-egui aos-bridged aos-mcpd; do
  cp -f "${CARGO_TARGET_DIR}/release/${b}" "${OUT}/bin/"
done

# Unified artefact: CUDA modeld already copied; also ship CPU-linked modeld.
if [ "$CPU_ONLY" = "1" ]; then
  cp -f "${OUT}/bin/aos-modeld" "${OUT}/bin/aos-modeld-cpu"
else
  echo "== cargo build --release (aos-modeld-cpu, no CUDA) =="
  if [ "$CPU_ONLY" != "1" ]; then aos_release_cost_start "native-cpu-companion"; fi
  cargo build --release -p aos-model --no-default-features
  cp -f "${CARGO_TARGET_DIR}/release/aos-modeld" "${OUT}/bin/aos-modeld-cpu"
  chmod +x "${OUT}/bin/aos-modeld-cpu"
  if [ "$CPU_ONLY" != "1" ]; then aos_release_cost_end; fi
fi
if command -v strip >/dev/null 2>&1; then
  echo "== strip release binaries =="
  strip --strip-unneeded "${OUT}/bin/"aos-* 2>/dev/null || strip "${OUT}/bin/"aos-* || true
fi

# CUDA runtime .so next to binaries (skip for CPU-only artefacts)
cuda_copied=0
if [ "$CPU_ONLY" != "1" ]; then
CUDA_HOME="${CUDA_HOME:-${CUDA_PATH:-/usr/local/cuda}}"
if command -v readlink >/dev/null 2>&1; then
  CUDA_HOME_REAL="$(readlink -f "${CUDA_HOME}" 2>/dev/null || true)"
else
  CUDA_HOME_REAL=""
fi
CUDA_LIB_CANDIDATES=(
  "${CUDA_HOME}"
  "${CUDA_HOME}/lib64"
  "${CUDA_HOME}/lib"
  "${CUDA_HOME}/targets/x86_64-linux/lib"
)
if [ -n "${CUDA_HOME_REAL}" ]; then
  CUDA_LIB_CANDIDATES+=(
    "${CUDA_HOME_REAL}"
    "${CUDA_HOME_REAL}/lib64"
    "${CUDA_HOME_REAL}/lib"
    "${CUDA_HOME_REAL}/targets/x86_64-linux/lib"
  )
fi
CUDA_LIB_CANDIDATES+=(
  /usr/local/cuda
  /usr/local/cuda/lib64
  /usr/local/cuda/lib
  /usr/local/cuda/targets/x86_64-linux/lib
  /usr/lib/x86_64-linux-gnu
)
# Map realpath -> canonical basename already placed in ${OUT}/bin (dedupe SONAME
# aliases: libcublasLt.so / .so.12 / .so.12.4.x used to be copied 3× with cp -L
# and blew past GitHub's 2 GiB release asset limit).
declare -A CUDA_REAL_TO_CANON=()
echo "== CUDA runtime (CUDA_HOME=${CUDA_HOME}) =="

copy_cuda_from_dir() {
  local dir="$1"
  local f base real canon
  [ -d "${dir}" ] || return 0
  case "${dir}" in
    */stubs) return 0 ;;
  esac
  # Globs must be expanded against ${dir}, never CWD (nullglob + libcudart.so* in
  # `for pat in` would wipe the pattern list when the repo root has no .so).
  local files=()
  shopt -s nullglob
  files=(
    "${dir}"/libcudart.so*
    "${dir}"/libcublas.so*
    "${dir}"/libcublasLt.so*
    "${dir}"/libnvJitLink.so*
    "${dir}"/libnvrtc.so*
    "${dir}"/libnvrtc-builtins.so*
  )
  shopt -u nullglob
  for f in "${files[@]}"; do
    [ -e "${f}" ] || continue
    case "${f}" in
      */stubs/*) continue ;;
    esac
    base="$(basename "${f}")"
    if command -v readlink >/dev/null 2>&1; then
      real="$(readlink -f "${f}" 2>/dev/null || true)"
    else
      real=""
    fi
    if [ -z "${real}" ] || [ ! -e "${real}" ]; then
      real="${f}"
    fi
    canon="${CUDA_REAL_TO_CANON[${real}]:-}"
    if [ -z "${canon}" ]; then
      canon="$(basename "${real}")"
      if [ ! -e "${OUT}/bin/${canon}" ]; then
        if ! cp -L "${real}" "${OUT}/bin/${canon}"; then
          echo "  WARN: cp failed ${real} -> ${OUT}/bin/${canon}" >&2
          continue
        fi
        echo "  + ${canon}  (depuis ${dir})"
        cuda_copied=$((cuda_copied + 1))
      fi
      CUDA_REAL_TO_CANON["${real}"]="${canon}"
    fi
    if [ "${base}" != "${canon}" ] && [ ! -e "${OUT}/bin/${base}" ]; then
      ln -sfn "${canon}" "${OUT}/bin/${base}"
      echo "  ~ ${base} -> ${canon}"
    fi
  done
}

for CUDA_LIB in "${CUDA_LIB_CANDIDATES[@]}"; do
  copy_cuda_from_dir "${CUDA_LIB}"
done
if [ "${cuda_copied}" -eq 0 ] && command -v ldconfig >/dev/null 2>&1; then
  echo "  fallback ldconfig…"
  while IFS= read -r so; do
    [ -n "${so}" ] || continue
    copy_cuda_from_dir "$(dirname "${so}")"
  done < <(ldconfig -p 2>/dev/null | awk '/libcudart\.so/ { print $NF }' || true)
fi
if [ "${cuda_copied}" -eq 0 ] && [ -d "${CUDA_HOME}" ] && command -v find >/dev/null 2>&1; then
  echo "  fallback find sous ${CUDA_HOME}…"
  while IFS= read -r f; do
    [ -n "${f}" ] || continue
    copy_cuda_from_dir "$(dirname "${f}")"
  done < <(find -L "${CUDA_HOME}" \( -type f -o -type l \) -name 'libcudart.so*' \
    ! -path '*/stubs/*' 2>/dev/null | head -n 40 || true)
fi
if [ "${cuda_copied}" -eq 0 ]; then
  msg="CUDA runtime .so introuvables"
  echo "DEBUG: listing CUDA_HOME=${CUDA_HOME}" >&2
  ls -la "${CUDA_HOME}" 2>/dev/null >&2 || true
  ls -la "${CUDA_HOME}/lib64" 2>/dev/null >&2 || true
  ls -la "${CUDA_HOME}/targets/x86_64-linux/lib" 2>/dev/null | head -n 40 >&2 || true
  find -L "${CUDA_HOME}" \( -type f -o -type l \) -name 'libcudart.so*' 2>/dev/null | head -n 20 >&2 || true
  if [ "${REQUIRE_CUDA}" = "1" ]; then echo "ERROR: ${msg}" >&2; exit 1; else echo "WARN: ${msg}" >&2; fi
fi
else
  echo "== CPU-only package — skipping CUDA runtime copy =="
fi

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

if [ -d "${ROOT}/share/modules/notes.aospkg" ]; then
  rm -rf "${OUT}/share/modules/notes.aospkg"
  cp -a "${ROOT}/share/modules/notes.aospkg" "${OUT}/share/modules/notes.aospkg"
elif [ -d "${ROOT}/modules/notes.aospkg" ]; then
  rm -rf "${OUT}/share/modules/notes.aospkg"
  cp -a "${ROOT}/modules/notes.aospkg" "${OUT}/share/modules/notes.aospkg"
fi
if [ "${PREVIEW_PROFILE}" != "minimal" ] || [ -n "${AOS_MODULE_PACK_RELEASE_TAG:-}" ]; then
  if [ -d "${ROOT}/share/modules/tasks.aospkg" ]; then
    rm -rf "${OUT}/share/modules/tasks.aospkg"
    cp -a "${ROOT}/share/modules/tasks.aospkg" "${OUT}/share/modules/tasks.aospkg"
  elif [ -d "${ROOT}/modules/tasks.aospkg" ]; then
    rm -rf "${OUT}/share/modules/tasks.aospkg"
    cp -a "${ROOT}/modules/tasks.aospkg" "${OUT}/share/modules/tasks.aospkg"
  fi
fi
if [ -d "${ROOT}/share/modules/ext-rt.aospkg" ]; then
  rm -rf "${OUT}/share/modules/ext-rt.aospkg"
  cp -a "${ROOT}/share/modules/ext-rt.aospkg" "${OUT}/share/modules/ext-rt.aospkg"
elif [ -d "${ROOT}/modules/ext-rt.aospkg" ]; then
  rm -rf "${OUT}/share/modules/ext-rt.aospkg"
  cp -a "${ROOT}/modules/ext-rt.aospkg" "${OUT}/share/modules/ext-rt.aospkg"
fi
if is_optional_module canvas; then
  rm -rf "${OUT:?}/share/modules/canvas.aospkg"
  echo "  canvas is an external optional pack"
elif [ -d "${ROOT}/share/modules/canvas.aospkg" ]; then
  rm -rf "${OUT}/share/modules/canvas.aospkg"
  cp -a "${ROOT}/share/modules/canvas.aospkg" "${OUT}/share/modules/canvas.aospkg"
elif [ -d "${ROOT}/modules/canvas.aospkg" ]; then
  rm -rf "${OUT}/share/modules/canvas.aospkg"
  cp -a "${ROOT}/modules/canvas.aospkg" "${OUT}/share/modules/canvas.aospkg"
fi
if is_optional_module create; then
  rm -rf "${OUT:?}/share/modules/create.aospkg"
  echo "  create is an external optional pack"
elif [ -d "${ROOT}/share/modules/create.aospkg" ]; then
  rm -rf "${OUT}/share/modules/create.aospkg"
  cp -a "${ROOT}/share/modules/create.aospkg" "${OUT}/share/modules/create.aospkg"
elif [ -d "${ROOT}/modules/create.aospkg" ]; then
  rm -rf "${OUT}/share/modules/create.aospkg"
  cp -a "${ROOT}/modules/create.aospkg" "${OUT}/share/modules/create.aospkg"
else
  echo "ERROR: create.aospkg absent — run modules/build-create.sh" >&2
  exit 1
fi
if ! is_optional_module create; then
  for rel in manifest.yaml module.wasm ui/index.json; do
    if [ ! -s "${OUT}/share/modules/create.aospkg/${rel}" ]; then
      echo "ERROR: create.aospkg incomplete — missing ${rel}" >&2
      exit 1
    fi
  done
fi

if is_optional_module illustration-studio; then
  rm -rf "${OUT:?}/share/modules/illustration-studio.aospkg"
  echo "  illustration-studio is an external optional pack"
elif [ -d "${ROOT}/share/modules/illustration-studio.aospkg" ]; then
  rm -rf "${OUT}/share/modules/illustration-studio.aospkg"
  cp -a "${ROOT}/share/modules/illustration-studio.aospkg" "${OUT}/share/modules/illustration-studio.aospkg"
elif [ -d "${ROOT}/modules/illustration-studio.aospkg" ]; then
  rm -rf "${OUT}/share/modules/illustration-studio.aospkg"
  cp -a "${ROOT}/modules/illustration-studio.aospkg" "${OUT}/share/modules/illustration-studio.aospkg"
else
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

if [ -d "${ROOT}/share/assets/illustration" ]; then
  rm -rf "${OUT}/share/assets/illustration"
  mkdir -p "${OUT}/share/assets"
  cp -a "${ROOT}/share/assets/illustration" "${OUT}/share/assets/illustration"
else
  echo "WARN: share/assets/illustration absent" >&2
fi

if [ -d "${ROOT}/share/illustration-renderer-pack" ]; then
  rm -rf "${OUT}/share/illustration-renderer-pack"
  mkdir -p "${OUT}/share"
  cp -a "${ROOT}/share/illustration-renderer-pack" "${OUT}/share/illustration-renderer-pack"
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

verify_packaged_catalogue_module() {
  local module="$1"
  local wasm="${OUT}/share/modules/${module}.aospkg/module.wasm"
  local manifest="${OUT}/share/modules/${module}.aospkg/manifest.yaml"
  local catalogue="${OUT}/share/modules/catalogue.yaml"
  if [ ! -s "${wasm}" ] || [ ! -s "${manifest}" ]; then
    echo "ERROR: packaged ${module}.aospkg incomplete" >&2
    exit 1
  fi
  local wasm_hash manifest_hash catalogue_hash
  wasm_hash="$(sha256_file "${wasm}")"
  manifest_hash="$(awk '$1 == "hash:" { sub(/^sha256:/, "", $2); print $2; exit }' "${manifest}")"
  catalogue_hash="$(awk -v module="${module}" \
    '$1 == "-" && $2 == "name:" { active = ($3 == module) }
     active && $1 == "hash:" { sub(/^sha256:/, "", $2); print $2; exit }' \
    "${catalogue}")"
  if [ -z "${catalogue_hash}" ]; then
    echo "ERROR: catalogue.yaml missing entry for ${module} (Preview must list shipped modules)" >&2
    exit 1
  fi
  if [ "${wasm_hash}" != "${manifest_hash}" ] || [ "${wasm_hash}" != "${catalogue_hash}" ]; then
    echo "ERROR: module hash mismatch for ${module} (wasm=${wasm_hash}, manifest=${manifest_hash}, catalogue=${catalogue_hash})" >&2
    exit 1
  fi
}

for module in notes ext-rt canvas create illustration-studio; do
  if is_optional_module "${module}"; then
    continue
  fi
  verify_packaged_catalogue_module "${module}"
done
if [ "${PREVIEW_PROFILE}" != "minimal" ] || [ -n "${AOS_MODULE_PACK_RELEASE_TAG:-}" ]; then
  verify_packaged_catalogue_module "tasks"
fi

mkdir -p "${OUT}/share"
echo "profile: ${PREVIEW_PROFILE}" > "${OUT}/share/preview-profile.yaml"

if [ -d "${ROOT}/skills" ]; then
  cp -a "${ROOT}/skills/." "${OUT}/share/skills/"
fi

mkdir -p "${OUT}/share/mcp"
if [ -f "${ROOT}/share/mcp/servers.yaml.example" ]; then
  cp -f "${ROOT}/share/mcp/servers.yaml.example" "${OUT}/share/mcp/servers.yaml.example"
elif [ -f "${ROOT}/var/mcp/servers.yaml.example" ]; then
  cp -f "${ROOT}/var/mcp/servers.yaml.example" "${OUT}/share/mcp/servers.yaml.example"
else
  cat > "${OUT}/share/mcp/servers.yaml.example" <<'EOF'
# MCP servers (stdio). Copy to var/mcp/servers.yaml and adapt.
# Use ${secret:name} for vault-backed API keys (Settings → Secrets).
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
  cp -a "${ROOT}/docs/fr/." "${OUT}/docs/fr/"
fi
cp -f "${ROOT}/LICENSE" "${OUT}/" 2>/dev/null || true
cp -f "${ROOT}/LICENSE-APACHE" "${OUT}/" 2>/dev/null || true
cp -f "${ROOT}/LICENSE-MIT" "${OUT}/" 2>/dev/null || true
cp -f "${ROOT}/NOTICE" "${OUT}/" 2>/dev/null || true
cp -f "${ROOT}/LICENSE-COMMERCIAL.md" "${OUT}/" 2>/dev/null || true
cp -f "$(dirname "$0")/install-linux.sh" "${OUT}/install.sh"
# P21.5 opt-in systemd --user wrappers (default install does not enable).
mkdir -p "${OUT}/services"
cp -f "$(dirname "$0")/services/aos-serverd.service" "${OUT}/services/"
cp -f "$(dirname "$0")/install-linux-service.sh" "${OUT}/install-linux-service.sh"
cp -f "$(dirname "$0")/uninstall-linux-service.sh" "${OUT}/uninstall-linux-service.sh"
chmod +x "${OUT}/bin/"* "${OUT}/install.sh" \
  "${OUT}/install-linux-service.sh" "${OUT}/uninstall-linux-service.sh"

cat > "${OUT}/README.txt" <<EOF
Akasha OS Preview ${VERSION} (Linux x64 ; NVIDIA ou CPU)

1. Prérequis : ~8 Go disque ; si GPU, driver NVIDIA récent et nvidia-smi OK
2. ./install.sh
   Données stables : ~/.local/share/agentos-preview (sessions, mémoire, notes).
   Lancer bin/aos-session depuis cette archive synchronise aussi vers ce préfixe.
3. Premier lancement : télécharge les modèles si besoin, puis le tutoriel
4. Agents agentic : skills (share/skills), MCP client (var/mcp/servers.yaml), CLI externes / Runtime (docs/harness.md), aos-mcpd optionnel (docs/mcp-server.md)
5. Voir FIRST-RUN.md, INSTALL.md, TESTER.md, docs/FEATURES.md (et docs/fr/ pour le français)
EOF

echo "== package prêt : ${OUT} =="
aos_release_cost_end
du -sh "${OUT}"
echo "== plus gros fichiers =="
du -ah "${OUT}" 2>/dev/null | sort -hr | head -n 25 || true
# Fail early if the tree alone already exceeds GitHub Release asset limit (~2 GiB),
# even before tar/gzip (archives of CUDA libs barely shrink).
MAX_BYTES=$((2 * 1024 * 1024 * 1024 - 1))
TREE_BYTES="$(du -sb "${OUT}" | awk '{print $1}')"
echo "taille arbre: ${TREE_BYTES} bytes (limite release ${MAX_BYTES})"
if [ "${TREE_BYTES}" -ge "${MAX_BYTES}" ]; then
  echo "ERROR: package ${OUT} exceeds GitHub Release 2 GiB asset limit" >&2
  exit 1
fi
