//! # aos-llama — Backend Manager llama.cpp via FFI (P1.1)
//!
//! Wrapper sûr et minimal sur `llama-cpp-sys-2` (API C de llama.cpp),
//! implémentant l'API unifiée interne des backends (specs-techniques §3.3) :
//! chargement avec **contrôle de placement** (`n_gpu_layers`, mode mmap),
//! inférence en streaming via callback, annulation coopérative
//! (`abort_callback`), métriques de timing.
//!
//! ## Correspondance plan de placement → paramètres llama.cpp (P1.2)
//!
//! | Plan (aos-placement) | llama.cpp |
//! |----------------------|-----------|
//! | couches en VRAM | `n_gpu_layers` (préfixe contigu, coût identique, ADR 0002) |
//! | multi-GPU (E9) | `split_mode=layer` + `tensor_split` / `main_gpu` |
//! | KV en VRAM | `offload_kqv = true` |
//! | KV type (E20) | `type_k` / `type_v` = Q8_0 (défaut GPU) ou F16 |
//! | tier DISK | `load_mode = MMAP` (page-in paresseux) ; `DIRECT_IO` en expérimental |
//! | couches RAM | calculées CPU (`n_threads`) — comportement natif llama.cpp |
//!
//! Non thread-safe par construction : un [`LlamaContext`] = un decode à la
//! fois. Le scheduler (`aos-modeld`) y envoie un **batch** de jusqu'à
//! `n_seq_max` séquences (continuous batching P5.1).

#![allow(non_snake_case)]
#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_void, CStr, CString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;

use llama_cpp_sys_2 as sys;

mod jinja_template;
mod streaming_utf8;

use streaming_utf8::StreamingUtf8;

pub mod semantic;

pub use semantic::{
    anchor_positions_from_pieces, semantic_prefix_len, snap_to_anchor, DEFAULT_BOUNDARY_MARKERS,
};

#[derive(Debug, Error, Clone)]
pub enum LlamaError {
    #[error("chemin modèle invalide (non UTF-8 / NUL)")]
    InvalidPath,
    #[error("échec de chargement du modèle: {0}")]
    ModelLoad(String),
    #[error("échec de création du contexte")]
    ContextCreate,
    #[error("échec d'application du chat template")]
    ChatTemplate,
    #[error("échec de tokenisation")]
    Tokenize,
    #[error("échec llama_decode (code {0})")]
    Decode(i32),
    #[error(
        "le prompt ne tient pas dans le contexte (prompt={prompt} + réserve_gen={gen_reserve} = {need} tokens > ctx={ctx})"
    )]
    PromptTooLong {
        prompt: usize,
        ctx: u32,
        gen_reserve: u32,
        need: usize,
    },
    #[error("échec snapshot / restore d'état llama")]
    StateIo,
    #[error("images fournies mais aucun projecteur mmproj chargé")]
    VisionUnavailable,
    #[error("vision / mtmd: {0}")]
    Vision(String),
}

impl LlamaError {
    pub fn prompt_too_long(prompt: usize, ctx: u32, max_tokens: u32) -> Self {
        let gen_reserve = max_tokens.saturating_add(8);
        let need = prompt.saturating_add(gen_reserve as usize);
        Self::PromptTooLong {
            prompt,
            ctx,
            gen_reserve,
            need,
        }
    }
}

/// Mode de chargement des poids (mapping tier DISK, §3.5.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMode {
    /// mmap + page cache OS (défaut ; lazy page-in depuis disque).
    Mmap,
    /// mmap + mlock (épinglé en RAM).
    MmapMlock,
    /// Chargement intégral en RAM (pas de mmap).
    NoMmap,
    /// Direct I/O (expérimental llama.cpp).
    DirectIo,
}

/// Type du cache KV (llama `type_k` / `type_v`, E20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KvType {
    /// FP16 — sûr partout (CPU, pas de flash-attn).
    F16,
    /// Q8_0 — ~½ VRAM KV, compatible flash-attn CUDA (défaut GPU).
    #[default]
    Q8_0,
}

impl KvType {
    /// Facteur octets KV vs F16 catalogue (q8 ≈ 0.5×).
    pub fn bytes_factor(self) -> f64 {
        match self {
            KvType::F16 => 1.0,
            KvType::Q8_0 => 0.5,
        }
    }

    /// Défaut Preview : Q8_0 si offload GPU + flash-attn, sinon F16.
    pub fn default_for(gpu_offload: bool, flash_attn: bool) -> Self {
        if gpu_offload && flash_attn {
            KvType::Q8_0
        } else {
            KvType::F16
        }
    }

    fn ggml(self) -> sys::ggml_type {
        match self {
            KvType::F16 => sys::GGML_TYPE_F16,
            KvType::Q8_0 => sys::GGML_TYPE_Q8_0,
        }
    }
}

/// Options de chargement = sortie concrète du Placement Manager réel.
#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// Couches en VRAM (plan : `n_layers_on(Tier::Vram)`).
    pub n_gpu_layers: i32,
    pub load_mode: LoadMode,
    /// KV cache en VRAM (plan : KV sur tier VRAM).
    pub offload_kqv: bool,
    pub n_ctx: u32,
    pub n_batch: u32,
    pub n_ubatch: u32,
    pub n_threads: i32,
    pub flash_attn: bool,
    /// Type K/V du cache (E20).
    pub kv_type: KvType,
    /// Contexte d'embeddings (pooling mean) au lieu de génération.
    pub embeddings: bool,
    /// Séquences simultanées (continuous batching P5.1). 1 = une à la fois.
    pub n_seq_max: u32,
    /// Proportions layer-pipeline par GPU (llama `tensor_split`). Vide = défaut.
    pub tensor_split: Vec<f32>,
    /// GPU principal (scratch / small tensors).
    pub main_gpu: i32,
    /// Chemin du projecteur multimodal (`mmproj-*.gguf`). `None` = texte seul.
    pub mmproj_path: Option<std::path::PathBuf>,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            n_gpu_layers: 0,
            load_mode: LoadMode::Mmap,
            offload_kqv: true,
            n_ctx: 4096,
            n_batch: 512,
            n_ubatch: 512,
            n_threads: 8,
            flash_attn: true,
            kv_type: KvType::F16,
            embeddings: false,
            n_seq_max: 1,
            tensor_split: vec![],
            main_gpu: 0,
            mmproj_path: None,
        }
    }
}

/// Backend global (init une fois par processus).
pub struct LlamaBackend {
    _private: (),
}

/// Native support required before a remote layer pipeline can be executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistributedLayerCapability {
    Unavailable,
    NativeRpc,
}

impl LlamaBackend {
    pub fn init() -> Self {
        ensure_llama_backend();
        Self { _private: () }
    }

    /// GPU avec offload supporté par ce build ?
    pub fn supports_gpu_offload() -> bool {
        unsafe { sys::llama_supports_gpu_offload() }
    }

    /// Reports whether the native llama.cpp build includes its RPC backend.
    /// This is a capability probe only; Akasha still requires an authenticated
    /// LAN adapter before exposing a distributed execution path.
    pub fn distributed_layer_capability() -> DistributedLayerCapability {
        ensure_llama_backend();
        if unsafe { sys::llama_supports_rpc() } {
            DistributedLayerCapability::NativeRpc
        } else {
            DistributedLayerCapability::Unavailable
        }
    }

    /// Max devices compilé dans llama.cpp (pas le nombre physique).
    pub fn max_devices() -> usize {
        unsafe { sys::llama_max_devices() }
    }

    /// Nombre de GPU/iGPU physiques enregistrés auprès de ggml (E9 / P5.2).
    ///
    /// Distinct de [`Self::max_devices`] (plafond de compilation, souvent 16).
    /// Retourne 0 si aucun accélérateur n'est visible.
    pub fn gpu_device_count() -> usize {
        ensure_llama_backend();
        unsafe {
            let n = sys::ggml_backend_dev_count();
            let mut gpus = 0usize;
            for i in 0..n {
                let dev = sys::ggml_backend_dev_get(i);
                if dev.is_null() {
                    continue;
                }
                let ty = sys::ggml_backend_dev_type(dev);
                if ty == sys::GGML_BACKEND_DEVICE_TYPE_GPU
                    || ty == sys::GGML_BACKEND_DEVICE_TYPE_IGPU
                {
                    gpus += 1;
                }
            }
            gpus
        }
    }
}

fn ensure_llama_backend() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        sys::llama_backend_init();
    });
}

impl Drop for LlamaBackend {
    fn drop(&mut self) {
        // Backend process-lifetime (Once) — ne pas free ici : modeld / gate
        // peuvent partager le même init.
    }
}

/// Modèle chargé (poids mappés/alloués selon [`LoadOptions`]).
pub struct LlamaModel {
    ptr: *mut sys::llama_model,
    pub n_layer: i32,
    pub size_bytes: u64,
    /// Effective GGUF file type reported by llama.cpp after the file opened.
    /// This is deliberately a stable name rather than a raw llama enum so
    /// callers do not couple their public metrics to a llama.cpp version.
    pub quantization: Option<&'static str>,
    chat_template: Option<CString>,
}

// Les pointeurs llama.cpp ne sont pas partagés entre threads sans
// synchronisation — le scheduler de modeld sérialise l'accès au contexte,
// donc le transfert entre threads est sûr ici (usage exclusif).
unsafe impl Send for LlamaModel {}
unsafe impl Sync for LlamaModel {}

impl LlamaModel {
    pub fn load(path: &Path, opts: &LoadOptions) -> Result<Self, LlamaError> {
        ensure_llama_backend();
        let cpath = CString::new(path.to_str().ok_or(LlamaError::InvalidPath)?)
            .map_err(|_| LlamaError::InvalidPath)?;
        let mut params = unsafe { sys::llama_model_default_params() };
        params.n_gpu_layers = opts.n_gpu_layers;
        params.split_mode = sys::LLAMA_SPLIT_MODE_LAYER;
        params.main_gpu = opts.main_gpu;
        // Keep buffer alive for the duration of `llama_model_load_from_file`.
        let mut split_buf: Vec<f32> = Vec::new();
        if !opts.tensor_split.is_empty() {
            let max = unsafe { sys::llama_max_devices() };
            split_buf = vec![0.0f32; max];
            for (i, &v) in opts.tensor_split.iter().enumerate().take(max) {
                split_buf[i] = v;
            }
            params.tensor_split = split_buf.as_ptr();
        }
        params.load_mode = match opts.load_mode {
            LoadMode::Mmap => sys::LLAMA_LOAD_MODE_MMAP,
            LoadMode::MmapMlock => sys::LLAMA_LOAD_MODE_MMAP_MLOCK,
            LoadMode::NoMmap => sys::LLAMA_LOAD_MODE_NONE,
            LoadMode::DirectIo => sys::LLAMA_LOAD_MODE_DIRECT_IO,
        };
        let ptr = unsafe { sys::llama_model_load_from_file(cpath.as_ptr(), params) };
        // Explicitly drop after FFI so the pointer stays valid during load.
        drop(split_buf);
        if ptr.is_null() {
            return Err(LlamaError::ModelLoad(path.display().to_string()));
        }
        let n_layer = unsafe { sys::llama_model_n_layer(ptr) };
        let size_bytes = unsafe { sys::llama_model_size(ptr) };
        let quantization = gguf_quantization_name(unsafe { sys::llama_model_ftype(ptr) });
        let chat_template = unsafe {
            let t = sys::llama_model_chat_template(ptr, std::ptr::null());
            if t.is_null() {
                None
            } else {
                Some(CStr::from_ptr(t).to_owned())
            }
        };
        Ok(Self {
            ptr,
            n_layer,
            size_bytes,
            quantization,
            chat_template,
        })
    }
}

/// Normalise les types GGUF utiles au planner. Les types plus fins (K, IQ,
/// etc.) gardent leur niveau de bits : le planner ne prétend pas pouvoir les
/// convertir à chaud.
fn gguf_quantization_name(ftype: sys::llama_ftype) -> Option<&'static str> {
    match ftype {
        sys::LLAMA_FTYPE_MOSTLY_F16 | sys::LLAMA_FTYPE_MOSTLY_BF16 => Some("f16"),
        sys::LLAMA_FTYPE_MOSTLY_Q8_0 => Some("q8"),
        sys::LLAMA_FTYPE_MOSTLY_Q6_K => Some("q6"),
        sys::LLAMA_FTYPE_MOSTLY_Q5_0
        | sys::LLAMA_FTYPE_MOSTLY_Q5_1
        | sys::LLAMA_FTYPE_MOSTLY_Q5_K_S
        | sys::LLAMA_FTYPE_MOSTLY_Q5_K_M => Some("q5"),
        sys::LLAMA_FTYPE_MOSTLY_Q4_0
        | sys::LLAMA_FTYPE_MOSTLY_Q4_1
        | sys::LLAMA_FTYPE_MOSTLY_Q4_K_S
        | sys::LLAMA_FTYPE_MOSTLY_Q4_K_M
        | sys::LLAMA_FTYPE_MOSTLY_IQ4_NL
        | sys::LLAMA_FTYPE_MOSTLY_IQ4_XS => Some("q4"),
        sys::LLAMA_FTYPE_MOSTLY_Q3_K_S
        | sys::LLAMA_FTYPE_MOSTLY_Q3_K_M
        | sys::LLAMA_FTYPE_MOSTLY_Q3_K_L
        | sys::LLAMA_FTYPE_MOSTLY_IQ3_XS
        | sys::LLAMA_FTYPE_MOSTLY_IQ3_XXS
        | sys::LLAMA_FTYPE_MOSTLY_IQ3_S
        | sys::LLAMA_FTYPE_MOSTLY_IQ3_M => Some("q3"),
        sys::LLAMA_FTYPE_MOSTLY_Q2_K
        | sys::LLAMA_FTYPE_MOSTLY_IQ2_XXS
        | sys::LLAMA_FTYPE_MOSTLY_IQ2_XS
        | sys::LLAMA_FTYPE_MOSTLY_Q2_K_S
        | sys::LLAMA_FTYPE_MOSTLY_IQ2_S
        | sys::LLAMA_FTYPE_MOSTLY_IQ2_M
        | sys::LLAMA_FTYPE_MOSTLY_Q2_0
        | sys::LLAMA_FTYPE_MOSTLY_TQ2_0 => Some("q2"),
        sys::LLAMA_FTYPE_MOSTLY_MXFP4_MOE | sys::LLAMA_FTYPE_MOSTLY_NVFP4 => Some("mxfp4"),
        _ => None,
    }
}

impl Drop for LlamaModel {
    fn drop(&mut self) {
        unsafe { sys::llama_model_free(self.ptr) };
    }
}

/// Paramètres de génération.
#[derive(Debug, Clone)]
pub struct GenParams {
    pub max_tokens: u32,
    pub temperature: f32,
    pub top_p: f32,
    pub seed: u32,
}

/// Raison d'arrêt d'une génération.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Eog,
    MaxTokens,
    Aborted,
    /// Cooperative pause for mid-token device migrate (E18). Not a cancel.
    Paused,
}

/// Statistiques d'une génération (Metrics Exporter, F-PLC-08 / E20).
#[derive(Debug, Clone)]
pub struct GenStats {
    pub prompt_tokens: u32,
    pub generated_tokens: u32,
    pub ttft_ms: f64,
    pub tok_s: f64,
    pub stopped: StopReason,
    /// Tokens de préfixe réutilisés (pas re-préremplis).
    pub prefix_hit_tokens: u32,
    /// Tokens draft acceptés (lookup speculative).
    pub draft_accepted: u32,
    /// Tokens proposés par le draft et effectivement vérifiés.
    pub draft_proposed: u32,
    /// Pas de vérification speculative (0 si pas de draft).
    pub draft_steps: u32,
    /// True when speculation stopped for compatibility or poor acceptance.
    pub draft_disabled: bool,
    /// Cause locale d'arrêt du spéculatif, sans contenu de prompt.
    pub draft_disable_reason: Option<DraftDisableReason>,
    /// Time spent verifying drafted tokens (diagnostic only).
    pub draft_verify_ms: f64,
}

/// Resultat d'un décodage token-level utilisé par le worker LAN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenDecodeResult {
    pub tokens: Vec<i32>,
    pub finished: bool,
}

impl GenStats {
    /// Tokens acceptés / pas de verify (0 si pas de speculative).
    pub fn draft_accept_avg(&self) -> Option<f64> {
        if self.draft_steps == 0 {
            None
        } else {
            Some(self.draft_accepted as f64 / self.draft_steps as f64)
        }
    }

    /// Part des tokens proposés qui ont été acceptés par le modèle principal.
    pub fn draft_acceptance_rate(&self) -> Option<f64> {
        if self.draft_proposed == 0 {
            None
        } else {
            Some(self.draft_accepted as f64 / self.draft_proposed as f64)
        }
    }

    /// Nombre moyen de tokens draft acceptés à chaque vérification.
    pub fn draft_tokens_per_step(&self) -> Option<f64> {
        self.draft_accept_avg()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftDisableReason {
    LowAcceptance,
    SlowerThanStandard,
    IncompatibleCache,
}

impl DraftDisableReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LowAcceptance => "low-acceptance",
            Self::SlowerThanStandard => "slower-than-standard",
            Self::IncompatibleCache => "cache-incompatible",
        }
    }
}

/// Stops lookup speculation only after enough evidence. `plain_ms_per_token`
/// is optional because a prompt can match immediately and leave no standard
/// decode sample for comparison.
fn speculation_disable_reason(
    steps: u32,
    accepted: u32,
    proposed: u32,
    verify_ms: f64,
    committed_tokens: u32,
    plain_ms_per_token: Option<f64>,
) -> Option<DraftDisableReason> {
    if steps < 4 || proposed == 0 {
        return None;
    }
    if accepted as f64 / (proposed as f64) < 0.25 {
        return Some(DraftDisableReason::LowAcceptance);
    }
    let speculative_ms_per_token = verify_ms / f64::from(committed_tokens.max(1));
    plain_ms_per_token
        .filter(|plain| *plain > 0.0 && speculative_ms_per_token > plain * 1.10)
        .map(|_| DraftDisableReason::SlowerThanStandard)
}

/// Longueur du préfixe commun (E20 prefix cache).
pub fn common_prefix_len(a: &[sys::llama_token], b: &[sys::llama_token]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

/// Prompt-lookup drafting : copie les tokens qui suivent un n-gram du prompt.
///
/// Cherche la plus longue clé `n ∈ [n_min, n_max]` se terminant sur `haystack`
/// (prompt + déjà généré) et renvoie jusqu'à `n_draft` tokens suivants.
pub fn prompt_lookup_draft(
    haystack: &[sys::llama_token],
    n_draft: usize,
    n_min: usize,
    n_max: usize,
) -> Vec<sys::llama_token> {
    if n_draft == 0 || haystack.len() < n_min + 1 {
        return Vec::new();
    }
    let n_max = n_max.min(haystack.len().saturating_sub(1)).max(n_min);
    for n in (n_min..=n_max).rev() {
        let key = &haystack[haystack.len() - n..];
        // Occurrences strictement avant le suffixe courant.
        let search_end = haystack.len() - n;
        for i in 0..search_end {
            if &haystack[i..i + n] == key {
                let start = i + n;
                let end = (start + n_draft).min(haystack.len());
                if end > start {
                    return haystack[start..end].to_vec();
                }
            }
        }
    }
    Vec::new()
}

/// Callback d'annulation ggml (appelé par le scheduler llama.cpp).
unsafe extern "C" fn abort_trampoline(data: *mut c_void) -> bool {
    let flag = unsafe { &*(data as *const AtomicBool) };
    flag.load(Ordering::SeqCst)
}

/// Job d'un batch continu (P5.1).
pub struct BatchItem {
    pub messages: Vec<(String, String)>,
    /// Tool definitions forwarded to templates with native tool support.
    pub tools: Vec<serde_json::Value>,
    pub params: GenParams,
    pub abort: Arc<AtomicBool>,
    /// Distinct from `abort`: stop at a token boundary and keep the stream (E18).
    pub pause: Arc<AtomicBool>,
}

/// Contexte d'inférence. `n_seq_max` > 1 active le continuous batching.
pub struct LlamaContext {
    ptr: *mut sys::llama_context,
    model: Arc<LlamaModel>,
    abort: Arc<AtomicBool>,
    n_ctx: u32,
    n_batch: u32,
    n_seq_max: u32,
    /// Tokens actuellement en KV pour seq 0 (prefix cache E20, chemin C1).
    seq0_tokens: Vec<sys::llama_token>,
    /// Cached semantic anchor indices in `seq0_tokens` (E21).
    seq0_anchors: Vec<usize>,
    /// Projecteur multimodal (libmtmd), si `LoadOptions::mmproj_path` était fourni.
    #[cfg(feature = "mtmd")]
    mtmd: Option<*mut sys::mtmd_context>,
}

unsafe impl Send for LlamaContext {}

impl LlamaContext {
    pub fn new(model: Arc<LlamaModel>, opts: &LoadOptions) -> Result<Self, LlamaError> {
        let mut params = unsafe { sys::llama_context_default_params() };
        params.n_ctx = opts.n_ctx;
        params.n_batch = opts.n_batch;
        params.n_ubatch = opts.n_ubatch;
        params.n_seq_max = opts.n_seq_max.max(1);
        params.n_threads = opts.n_threads;
        params.n_threads_batch = opts.n_threads;
        params.offload_kqv = opts.offload_kqv;
        // Cache KV unifié : un seul stream d'attention (meilleur decode multi-seq).
        params.kv_unified = true;
        params.embeddings = opts.embeddings;
        if opts.embeddings {
            params.pooling_type = sys::LLAMA_POOLING_TYPE_MEAN;
        }
        params.flash_attn_type = if opts.flash_attn {
            sys::LLAMA_FLASH_ATTN_TYPE_ENABLED
        } else {
            sys::LLAMA_FLASH_ATTN_TYPE_DISABLED
        };
        let kv_ty = opts.kv_type.ggml();
        params.type_k = kv_ty;
        params.type_v = kv_ty;
        let abort = Arc::new(AtomicBool::new(false));
        // Pointeur stable vers le flag pour la callback C : l'AtomicBool vit
        // dans l'Arc stocké dans le contexte, libéré après llama_free.
        params.abort_callback = Some(abort_trampoline);
        params.abort_callback_data = Arc::as_ptr(&abort) as *mut c_void;

        let ptr = unsafe { sys::llama_init_from_model(model.ptr, params) };
        if ptr.is_null() {
            return Err(LlamaError::ContextCreate);
        }
        #[cfg(feature = "mtmd")]
        let mtmd = if let Some(mmproj) = &opts.mmproj_path {
            let path = mmproj
                .to_str()
                .ok_or(LlamaError::InvalidPath)
                .and_then(|s| CString::new(s).map_err(|_| LlamaError::InvalidPath))?;
            let mtmd_params = unsafe { sys::mtmd_context_params_default() };
            let ctx = unsafe { sys::mtmd_init_from_file(path.as_ptr(), model.ptr, mtmd_params) };
            if ctx.is_null() {
                unsafe { sys::llama_free(ptr) };
                return Err(LlamaError::Vision(format!(
                    "échec mtmd_init_from_file({})",
                    mmproj.display()
                )));
            }
            Some(ctx)
        } else {
            None
        };
        Ok(Self {
            ptr,
            model,
            abort,
            n_ctx: opts.n_ctx,
            n_batch: opts.n_batch.max(1),
            n_seq_max: opts.n_seq_max.max(1),
            seq0_tokens: Vec::new(),
            seq0_anchors: vec![0],
            #[cfg(feature = "mtmd")]
            mtmd,
        })
    }

    /// `true` si un projecteur mmproj est chargé.
    pub fn has_vision(&self) -> bool {
        #[cfg(feature = "mtmd")]
        {
            self.mtmd.is_some()
        }
        #[cfg(not(feature = "mtmd"))]
        {
            false
        }
    }

    /// Demande d'annulation (prend effet à la frontière de token courante).
    pub fn abort(&self) {
        self.abort.store(true, Ordering::SeqCst);
    }

    pub fn abort_handle(&self) -> Arc<AtomicBool> {
        self.abort.clone()
    }

    /// Applique le chat template du modèle (fallback ChatML si absent).
    fn render_prompt(
        &self,
        messages: &[(String, String)],
        tools: &[serde_json::Value],
    ) -> Result<String, LlamaError> {
        let model = &self.model;
        match &model.chat_template {
            Some(tmpl) => {
                let tmpl_s = tmpl.to_string_lossy();
                // The native matcher accepts only role/content pairs: it cannot
                // receive tool definitions, even when it recognizes this template.
                if !tools.is_empty() {
                    return jinja_template::apply_jinja_chat_template(
                        &tmpl_s, messages, true, tools,
                    )
                    .map(|rendered| suppress_hybrid_thinking(&rendered, &tmpl_s))
                    .map_err(|error| {
                        eprintln!("[llama] tool chat template: {error}");
                        LlamaError::ChatTemplate
                    });
                }
                let croles: Vec<CString> = messages
                    .iter()
                    .map(|(r, _)| CString::new(r.as_str()).unwrap_or_default())
                    .collect();
                let ccontents: Vec<CString> = messages
                    .iter()
                    .map(|(_, c)| CString::new(c.as_str()).unwrap_or_default())
                    .collect();
                let raw: Vec<sys::llama_chat_message> = croles
                    .iter()
                    .zip(&ccontents)
                    .map(|(r, c)| sys::llama_chat_message {
                        role: r.as_ptr(),
                        content: c.as_ptr(),
                    })
                    .collect();
                let mut cap: usize = messages
                    .iter()
                    .map(|(r, c)| r.len() + c.len())
                    .sum::<usize>()
                    + 8 * 1024;
                loop {
                    let mut buf = vec![0i8; cap];
                    let n = unsafe {
                        sys::llama_chat_apply_template(
                            tmpl.as_ptr(),
                            raw.as_ptr(),
                            raw.len(),
                            true,
                            buf.as_mut_ptr(),
                            buf.len() as i32,
                        )
                    };
                    if n < 0 {
                        // Native matcher cannot parse complex Jinja (e.g. Gemma 4 tool-calling
                        // templates embedded in GGUF). Render with minijinja instead.
                        if let Ok(rendered) =
                            jinja_template::apply_jinja_chat_template(
                                &tmpl_s,
                                messages,
                                true,
                                tools,
                            )
                        {
                            return Ok(suppress_hybrid_thinking(&rendered, &tmpl_s));
                        }
                        return Err(LlamaError::ChatTemplate);
                    }
                    if n as usize <= buf.len() {
                        let bytes: Vec<u8> = buf[..n as usize].iter().map(|b| *b as u8).collect();
                        let rendered = String::from_utf8_lossy(&bytes).into_owned();
                        return Ok(suppress_hybrid_thinking(&rendered, &tmpl_s));
                    }
                    cap = n as usize + 1024;
                }
            }
            None => {
                // Fallback ChatML minimal.
                let mut s = String::new();
                for (r, c) in messages {
                    s.push_str(&format!("<|im_start|>{r}\n{c}<|im_end|>\n"));
                }
                s.push_str("<|im_start|>assistant\n");
                Ok(s)
            }
        }
    }

    fn tokenize(&self, text: &str, add_special: bool) -> Result<Vec<sys::llama_token>, LlamaError> {
        let vocab = unsafe { sys::llama_model_get_vocab(self.model.ptr) };
        let ctext = CString::new(text).map_err(|_| LlamaError::Tokenize)?;
        let mut cap = text.len() / 2 + 64;
        loop {
            let mut tokens = vec![0 as sys::llama_token; cap];
            let n = unsafe {
                sys::llama_tokenize(
                    vocab,
                    ctext.as_ptr(),
                    ctext.as_bytes().len() as i32,
                    tokens.as_mut_ptr(),
                    tokens.len() as i32,
                    add_special,
                    true,
                )
            };
            if n >= 0 {
                tokens.truncate(n as usize);
                return Ok(tokens);
            }
            // n négatif = capacité requise.
            cap = (-n) as usize + 64;
        }
    }

    fn token_to_bytes(&self, token: sys::llama_token) -> Vec<u8> {
        let vocab = unsafe { sys::llama_model_get_vocab(self.model.ptr) };
        let mut buf = [0i8; 256];
        let n = unsafe {
            sys::llama_detokenize(
                vocab,
                &token,
                1,
                buf.as_mut_ptr(),
                buf.len() as i32,
                true,
                false,
            )
        };
        if n <= 0 {
            return Vec::new();
        }
        buf[..n as usize].iter().map(|b| *b as u8).collect()
    }

    fn token_to_piece(&self, token: sys::llama_token) -> String {
        String::from_utf8_lossy(&self.token_to_bytes(token)).into_owned()
    }

    /// Génère une réponse en streaming (texte seul).
    ///
    /// `on_delta` est appelé pour chaque fragment de texte ; retourner `false`
    /// demande l'arrêt coopératif (annulation à la frontière de token, §3.6).
    pub fn generate(
        &mut self,
        messages: &[(String, String)],
        params: &GenParams,
        on_delta: impl FnMut(&str) -> bool,
    ) -> Result<GenStats, LlamaError> {
        self.generate_with_tools(messages, &[], params, on_delta)
    }

    /// Génère une réponse avec des définitions d'outils natives pour les
    /// templates Jinja qui les prennent en charge (notamment Gemma 4).
    pub fn generate_with_tools(
        &mut self,
        messages: &[(String, String)],
        tools: &[serde_json::Value],
        params: &GenParams,
        on_delta: impl FnMut(&str) -> bool,
    ) -> Result<GenStats, LlamaError> {
        self.generate_with_images_and_tools(
            messages,
            tools,
            params,
            &[] as &[&Path],
            on_delta,
        )
    }

    /// Comme [`Self::generate`], avec chemins d'images locaux (PNG/JPEG) pour le
    /// dernier tour utilisateur. Erreur si `images` non vide sans mmproj.
    pub fn generate_with_images(
        &mut self,
        messages: &[(String, String)],
        params: &GenParams,
        images: &[impl AsRef<Path>],
        on_delta: impl FnMut(&str) -> bool,
    ) -> Result<GenStats, LlamaError> {
        self.generate_with_images_and_tools(messages, &[], params, images, on_delta)
    }

    /// Comme [`Self::generate_with_images`], avec des définitions d'outils
    /// natives transmises au template de chat.
    pub fn generate_with_images_and_tools(
        &mut self,
        messages: &[(String, String)],
        tools: &[serde_json::Value],
        params: &GenParams,
        images: &[impl AsRef<Path>],
        mut on_delta: impl FnMut(&str) -> bool,
    ) -> Result<GenStats, LlamaError> {
        self.abort.store(false, Ordering::SeqCst);

        if !images.is_empty() && !self.has_vision() {
            return Err(LlamaError::VisionUnavailable);
        }

        // KV cache vierge pour cette requête (v1 single-sequence / smoke).
        unsafe {
            let mem = sys::llama_get_memory(self.ptr);
            sys::llama_memory_clear(mem, true);
        }
        self.seq0_tokens.clear();

        let n_prompt = if images.is_empty() {
            let prompt = self.render_prompt(messages, tools)?;
            let prompt_tokens = self.tokenize(&prompt, false)?;
            let n_prompt = prompt_tokens.len();
            if n_prompt + params.max_tokens as usize + 8 > self.n_ctx_seq() as usize {
                return Err(LlamaError::prompt_too_long(
                    n_prompt,
                    self.n_ctx_seq(),
                    params.max_tokens,
                ));
            }
            self.prefill_text_tokens(&prompt_tokens)?;
            n_prompt
        } else {
            self.prefill_vision(messages, images, tools)?
        };

        // Sampler chain : top_p → temp → dist.
        let sparams = unsafe { sys::llama_sampler_chain_default_params() };
        let smpl = unsafe { sys::llama_sampler_chain_init(sparams) };
        unsafe {
            sys::llama_sampler_chain_add(smpl, sys::llama_sampler_init_top_p(params.top_p, 1));
            sys::llama_sampler_chain_add(smpl, sys::llama_sampler_init_temp(params.temperature));
            sys::llama_sampler_chain_add(smpl, sys::llama_sampler_init_dist(params.seed));
        }
        let vocab = unsafe { sys::llama_model_get_vocab(self.model.ptr) };

        let t_start = Instant::now();

        let mut generated = 0u32;
        let mut ttft_ms = f64::MAX;
        let mut cur: sys::llama_token;
        let mut utf8 = StreamingUtf8::default();

        // Premier token.
        cur = unsafe { sys::llama_sampler_sample(smpl, self.ptr, -1) };
        let mut stopped = loop {
            if self.abort.load(Ordering::SeqCst) {
                break StopReason::Aborted;
            }
            if unsafe { sys::llama_vocab_is_eog(vocab, cur) } {
                break StopReason::Eog;
            }
            if generated >= params.max_tokens {
                break StopReason::MaxTokens;
            }
            if ttft_ms == f64::MAX {
                ttft_ms = t_start.elapsed().as_secs_f64() * 1000.0;
            }
            let piece = utf8.push(&self.token_to_bytes(cur));
            if !piece.is_empty() && !on_delta(&piece) {
                break StopReason::Aborted;
            }
            generated += 1;

            // Decode du prochain token.
            let mut tok = cur;
            let batch = unsafe { sys::llama_batch_get_one(&mut tok, 1) };
            let rc = unsafe { sys::llama_decode(self.ptr, batch) };
            if rc != 0 {
                unsafe { sys::llama_sampler_free(smpl) };
                return Err(LlamaError::Decode(rc));
            }
            cur = unsafe { sys::llama_sampler_sample(smpl, self.ptr, -1) };
        };

        unsafe { sys::llama_sampler_free(smpl) };

        if matches!(stopped, StopReason::Eog | StopReason::MaxTokens) {
            let tail = utf8.finish();
            if !tail.is_empty() && !on_delta(&tail) {
                stopped = StopReason::Aborted;
            }
        }

        let total = t_start.elapsed().as_secs_f64();
        let ttft = if ttft_ms == f64::MAX {
            total * 1000.0
        } else {
            ttft_ms
        };
        let decode_s = (total - ttft / 1000.0).max(1e-6);
        Ok(GenStats {
            prompt_tokens: n_prompt as u32,
            generated_tokens: generated,
            ttft_ms: ttft,
            tok_s: generated as f64 / decode_s,
            stopped,
            prefix_hit_tokens: 0,
            draft_accepted: 0,
            draft_proposed: 0,
            draft_steps: 0,
            draft_disabled: false,
            draft_disable_reason: None,
            draft_verify_ms: 0.0,
        })
    }

    fn prefill_text_tokens(
        &mut self,
        prompt_tokens: &[sys::llama_token],
    ) -> Result<(), LlamaError> {
        let n_prompt = prompt_tokens.len();
        let mut batch = unsafe { sys::llama_batch_init(self.n_batch as i32, 0, 1) };
        let mut off = 0usize;
        while off < n_prompt {
            batch.n_tokens = 0;
            let take = (n_prompt - off).min(self.n_batch as usize);
            for j in 0..take {
                let is_last = off + j + 1 == n_prompt;
                unsafe {
                    Self::batch_add(
                        &mut batch,
                        prompt_tokens[off + j],
                        (off + j) as sys::llama_pos,
                        0,
                        is_last,
                    );
                }
            }
            let rc = unsafe { sys::llama_decode(self.ptr, batch) };
            if rc != 0 {
                unsafe { sys::llama_batch_free(batch) };
                return Err(LlamaError::Decode(rc));
            }
            off += take;
        }
        unsafe { sys::llama_batch_free(batch) };
        Ok(())
    }

    /// Prépare seq 0 à partir d'identifiants de tokens déjà calculés.
    ///
    /// Ce chemin est réservé aux transports internes qui ont leur propre
    /// tokeniseur. Il repart d'un KV propre afin qu'un assignment worker ne
    /// puisse pas réutiliser implicitement le contexte d'un autre travail.
    pub fn prefill_token_ids(&mut self, input_tokens: &[i32]) -> Result<(), LlamaError> {
        if input_tokens.is_empty() || input_tokens.len() + 8 > self.n_ctx_seq() as usize {
            return Err(LlamaError::prompt_too_long(
                input_tokens.len(),
                self.n_ctx_seq(),
                0,
            ));
        }
        unsafe {
            let mem = sys::llama_get_memory(self.ptr);
            sys::llama_memory_clear(mem, true);
        }
        self.seq0_tokens.clear();
        let tokens: Vec<sys::llama_token> = input_tokens.to_vec();
        self.prefill_text_tokens(&tokens)?;
        self.seq0_tokens = tokens;
        self.refresh_seq0_anchors();
        Ok(())
    }

    /// Decode une séquence token-level après [`Self::prefill_token_ids`].
    pub fn decode_token_ids(
        &mut self,
        max_tokens: u32,
        abort: &AtomicBool,
    ) -> Result<TokenDecodeResult, LlamaError> {
        if max_tokens == 0 {
            return Ok(TokenDecodeResult {
                tokens: Vec::new(),
                finished: true,
            });
        }
        self.abort.store(false, Ordering::SeqCst);
        let smpl = Self::make_sampler(&GenParams {
            max_tokens,
            temperature: 0.7,
            top_p: 0.95,
            seed: 42,
        });
        let vocab = unsafe { sys::llama_model_get_vocab(self.model.ptr) };
        let mut generated = Vec::new();
        let mut current = unsafe { sys::llama_sampler_sample(smpl, self.ptr, -1) };
        let mut finished = false;

        for _ in 0..max_tokens {
            if abort.load(Ordering::SeqCst) {
                self.abort();
                break;
            }
            if unsafe { sys::llama_vocab_is_eog(vocab, current) } {
                finished = true;
                break;
            }
            generated.push(current);
            self.seq0_tokens.push(current);
            let mut token = current;
            let batch = unsafe { sys::llama_batch_get_one(&mut token, 1) };
            let rc = unsafe { sys::llama_decode(self.ptr, batch) };
            if rc != 0 {
                unsafe { sys::llama_sampler_free(smpl) };
                return Err(LlamaError::Decode(rc));
            }
            current = unsafe { sys::llama_sampler_sample(smpl, self.ptr, -1) };
        }
        if generated.len() as u32 >= max_tokens {
            finished = true;
        }
        unsafe { sys::llama_sampler_free(smpl) };
        self.refresh_seq0_anchors();
        Ok(TokenDecodeResult {
            tokens: generated,
            finished,
        })
    }

    /// Prefill multimodal via libmtmd. Retourne le nombre de positions consommées.
    #[cfg(feature = "mtmd")]
    fn prefill_vision(
        &mut self,
        messages: &[(String, String)],
        images: &[impl AsRef<Path>],
        tools: &[serde_json::Value],
    ) -> Result<usize, LlamaError> {
        let mtmd = self.mtmd.ok_or(LlamaError::VisionUnavailable)?;
        let marker = unsafe {
            let p = sys::mtmd_default_marker();
            if p.is_null() {
                "<__media__>"
            } else {
                CStr::from_ptr(p).to_str().unwrap_or("<__media__>")
            }
        };
        let mut msgs = messages.to_vec();
        if let Some((_, content)) = msgs.iter_mut().rev().find(|(r, _)| r == "user") {
            let mut prefix = String::new();
            for _ in 0..images.len().min(4) {
                prefix.push_str(marker);
                prefix.push('\n');
            }
            *content = format!("{prefix}{content}");
        }
        let prompt = self.render_prompt(&msgs, tools)?;
        let cprompt = CString::new(prompt.as_str()).map_err(|_| LlamaError::Tokenize)?;
        let text = sys::mtmd_input_text {
            text: cprompt.as_ptr(),
            text_len: prompt.len(),
            add_special: true,
            parse_special: true,
        };

        let mut bitmaps: Vec<*mut sys::mtmd_bitmap> = Vec::new();
        let mut bitmap_ptrs: Vec<*const sys::mtmd_bitmap> = Vec::new();
        for path in images.iter().take(4) {
            let path_c = path
                .as_ref()
                .to_str()
                .ok_or(LlamaError::InvalidPath)
                .and_then(|s| CString::new(s).map_err(|_| LlamaError::InvalidPath))?;
            let wrap = unsafe {
                sys::mtmd_helper_bitmap_init_from_file(
                    mtmd,
                    path_c.as_ptr(),
                    false,
                    sys::mtmd_helper_init_opt_default(),
                )
            };
            if wrap.bitmap.is_null() {
                for b in bitmaps {
                    unsafe { sys::mtmd_bitmap_free(b) };
                }
                return Err(LlamaError::Vision(format!(
                    "échec lecture image {}",
                    path.as_ref().display()
                )));
            }
            bitmap_ptrs.push(wrap.bitmap as *const _);
            bitmaps.push(wrap.bitmap);
            // video_ctx unused for still images
            if !wrap.video_ctx.is_null() {
                unsafe { sys::mtmd_helper_video_free(wrap.video_ctx) };
            }
        }

        let chunks = unsafe { sys::mtmd_input_chunks_init() };
        if chunks.is_null() {
            for b in bitmaps {
                unsafe { sys::mtmd_bitmap_free(b) };
            }
            return Err(LlamaError::Vision("mtmd_input_chunks_init".into()));
        }
        let tok_rc = unsafe {
            sys::mtmd_tokenize(
                mtmd,
                chunks,
                &text,
                bitmap_ptrs.as_mut_ptr(),
                bitmap_ptrs.len(),
            )
        };
        for b in bitmaps {
            unsafe { sys::mtmd_bitmap_free(b) };
        }
        if tok_rc != 0 {
            unsafe { sys::mtmd_input_chunks_free(chunks) };
            return Err(LlamaError::Vision(format!("mtmd_tokenize rc={tok_rc}")));
        }

        let mut n_past: sys::llama_pos = 0;
        let eval_rc = unsafe {
            sys::mtmd_helper_eval_chunks(
                mtmd,
                self.ptr,
                chunks,
                0,
                0,
                self.n_batch as i32,
                true,
                &mut n_past,
            )
        };
        unsafe { sys::mtmd_input_chunks_free(chunks) };
        if eval_rc != 0 {
            return Err(LlamaError::Vision(format!(
                "mtmd_helper_eval_chunks rc={eval_rc}"
            )));
        }
        Ok(n_past as usize)
    }

    #[cfg(not(feature = "mtmd"))]
    fn prefill_vision(
        &mut self,
        _messages: &[(String, String)],
        _images: &[impl AsRef<Path>],
        _tools: &[serde_json::Value],
    ) -> Result<usize, LlamaError> {
        Err(LlamaError::VisionUnavailable)
    }

    pub fn n_seq_max(&self) -> u32 {
        self.n_seq_max
    }

    /// Tokens en KV pour seq 0 (prefix cache).
    pub fn seq0_tokens(&self) -> &[sys::llama_token] {
        &self.seq0_tokens
    }

    /// Snapshot complet du contexte (`llama_state_get_data`, E18/E20).
    pub fn state_get(&self) -> Result<Vec<u8>, LlamaError> {
        let size = unsafe { sys::llama_state_get_size(self.ptr) };
        if size == 0 {
            return Err(LlamaError::StateIo);
        }
        let mut buf = vec![0u8; size];
        let n = unsafe { sys::llama_state_get_data(self.ptr, buf.as_mut_ptr(), buf.len()) };
        if n == 0 || n > buf.len() {
            return Err(LlamaError::StateIo);
        }
        buf.truncate(n);
        Ok(buf)
    }

    /// Restore complet (`llama_state_set_data`). Met à jour `seq0_tokens` si fourni.
    pub fn state_set(
        &mut self,
        data: &[u8],
        seq0_tokens: Option<Vec<sys::llama_token>>,
    ) -> Result<(), LlamaError> {
        let n = unsafe { sys::llama_state_set_data(self.ptr, data.as_ptr(), data.len()) };
        if n == 0 {
            return Err(LlamaError::StateIo);
        }
        if let Some(toks) = seq0_tokens {
            self.seq0_tokens = toks;
            self.refresh_seq0_anchors();
        }
        Ok(())
    }

    /// Snapshot d'une séquence (`llama_state_seq_get_data`).
    pub fn state_seq_get(&self, seq_id: sys::llama_seq_id) -> Result<Vec<u8>, LlamaError> {
        let size = unsafe { sys::llama_state_seq_get_size(self.ptr, seq_id) };
        if size == 0 {
            return Err(LlamaError::StateIo);
        }
        let mut buf = vec![0u8; size];
        let n =
            unsafe { sys::llama_state_seq_get_data(self.ptr, buf.as_mut_ptr(), buf.len(), seq_id) };
        if n == 0 || n > buf.len() {
            return Err(LlamaError::StateIo);
        }
        buf.truncate(n);
        Ok(buf)
    }

    /// Restore d'une séquence.
    pub fn state_seq_set(
        &mut self,
        data: &[u8],
        seq_id: sys::llama_seq_id,
    ) -> Result<(), LlamaError> {
        let n =
            unsafe { sys::llama_state_seq_set_data(self.ptr, data.as_ptr(), data.len(), seq_id) };
        if n == 0 {
            return Err(LlamaError::StateIo);
        }
        if seq_id == 0 {
            // Caller should refresh seq0_tokens separately when known.
        }
        Ok(())
    }

    /// Restore une séquence KV et ses tokens de référence.
    ///
    /// `llama_state_seq_set_data` restaure la mémoire native mais ne connaît
    /// pas le miroir `seq0_tokens` utilisé par les chemins de cache et de
    /// décodage. Cette variante maintient les deux états synchronisés.
    pub fn state_seq_set_with_tokens(
        &mut self,
        data: &[u8],
        seq_id: sys::llama_seq_id,
        seq0_tokens: Option<Vec<sys::llama_token>>,
    ) -> Result<(), LlamaError> {
        self.state_seq_set(data, seq_id)?;
        if seq_id == 0 {
            if let Some(tokens) = seq0_tokens {
                self.seq0_tokens = tokens;
                self.refresh_seq0_anchors();
            }
        }
        Ok(())
    }

    /// Prépare le KV seq 0 pour `prompt_tokens` : réutilise le préfixe commun,
    /// avec ancrage sémantique aux frontières tour/outil/pensée (E21).
    /// Retourne le nombre de tokens déjà en cache (hit).
    fn prepare_seq0_prefix(&mut self, prompt_tokens: &[sys::llama_token]) -> usize {
        // Always evaluate the last prompt token for fresh logits. Performing
        // two consecutive rewinds (trim, then last-token refresh) is unsupported
        // by recurrent caches with a pending, single-use rollback snapshot.
        let l = semantic_prefix_len(&self.seq0_tokens, prompt_tokens, &self.seq0_anchors)
            .min(prompt_tokens.len().saturating_sub(1));
        let mem = unsafe { sys::llama_get_memory(self.ptr) };
        if l == 0 {
            self.reset_seq0_memory();
            return 0;
        }
        if l < self.seq0_tokens.len() {
            // Coupe le surplus (générations précédentes ou prompt raccourci).
            if !unsafe { sys::llama_memory_seq_rm(mem, 0, l as sys::llama_pos, -1) } {
                self.reset_seq0_memory();
                return 0;
            }
            self.seq0_tokens.truncate(l);
            self.seq0_anchors.retain(|&p| p <= l);
            if self.seq0_anchors.is_empty() {
                self.seq0_anchors.push(0);
            }
        }
        l
    }

    fn reset_seq0_memory(&mut self) {
        unsafe { sys::llama_memory_clear(sys::llama_get_memory(self.ptr), true) };
        self.seq0_tokens.clear();
        self.seq0_anchors = vec![0];
    }

    /// Rebuild only committed tokens after an unsupported native rollback.
    fn rebuild_seq0_memory(&mut self) -> Result<(), LlamaError> {
        let committed = std::mem::take(&mut self.seq0_tokens);
        self.reset_seq0_memory();
        if !committed.is_empty() {
            self.prefill_seq0_from(&committed, 0)?;
        }
        Ok(())
    }

    fn refresh_seq0_anchors(&mut self) {
        let pieces: Vec<String> = self
            .seq0_tokens
            .iter()
            .map(|&t| self.token_to_piece(t))
            .collect();
        self.seq0_anchors = anchor_positions_from_pieces(&pieces, DEFAULT_BOUNDARY_MARKERS);
    }

    /// Prefill seq 0 à partir de `from` (suffixe seulement).
    fn prefill_seq0_from(
        &mut self,
        prompt_tokens: &[sys::llama_token],
        from: usize,
    ) -> Result<(), LlamaError> {
        if from >= prompt_tokens.len() {
            // Prompt entièrement en KV : rafraîchir les logits sur le dernier token
            // sans re-décoder une position déjà occupée (llama_decode → -1).
            if prompt_tokens.is_empty() {
                return Ok(());
            }
            let n = prompt_tokens.len();
            let last = prompt_tokens[n - 1];
            let last_pos = (n - 1) as sys::llama_pos;
            let mem = unsafe { sys::llama_get_memory(self.ptr) };
            if !unsafe { sys::llama_memory_seq_rm(mem, 0, last_pos, -1) } {
                self.reset_seq0_memory();
                return self.prefill_seq0_from(prompt_tokens, 0);
            }
            self.seq0_tokens.truncate(n.saturating_sub(1));
            let mut batch = unsafe { sys::llama_batch_init(1, 0, 1) };
            unsafe {
                Self::batch_add(&mut batch, last, last_pos, 0, true);
            }
            let rc = unsafe { sys::llama_decode(self.ptr, batch) };
            unsafe { sys::llama_batch_free(batch) };
            if rc != 0 {
                return Err(LlamaError::Decode(rc));
            }
            self.seq0_tokens = prompt_tokens.to_vec();
            self.refresh_seq0_anchors();
            return Ok(());
        }
        let mut batch = unsafe { sys::llama_batch_init(self.n_batch as i32, 0, 1) };
        let n_prompt = prompt_tokens.len();
        let mut off = from;
        while off < n_prompt {
            batch.n_tokens = 0;
            let take = (n_prompt - off).min(self.n_batch as usize);
            for j in 0..take {
                let is_last = off + j + 1 == n_prompt;
                unsafe {
                    Self::batch_add(
                        &mut batch,
                        prompt_tokens[off + j],
                        (off + j) as sys::llama_pos,
                        0,
                        is_last,
                    );
                }
            }
            let rc = unsafe { sys::llama_decode(self.ptr, batch) };
            if rc != 0 {
                unsafe { sys::llama_batch_free(batch) };
                return Err(LlamaError::Decode(rc));
            }
            off += take;
        }
        unsafe { sys::llama_batch_free(batch) };
        self.seq0_tokens = prompt_tokens.to_vec();
        self.refresh_seq0_anchors();
        Ok(())
    }

    /// Après génération : ne garde que le prompt en KV (prêt pour le tour suivant).
    fn trim_seq0_to_prompt(&mut self, n_prompt: usize) {
        if n_prompt < self.seq0_tokens.len() {
            let mem = unsafe { sys::llama_get_memory(self.ptr) };
            if !unsafe { sys::llama_memory_seq_rm(mem, 0, n_prompt as sys::llama_pos, -1) } {
                // The native cache still contains generated positions. Do not
                // truncate the token mirror and falsely claim a reusable prefix.
                self.reset_seq0_memory();
                return;
            }
            self.seq0_tokens.truncate(n_prompt);
            self.seq0_anchors.retain(|&p| p <= n_prompt);
            if self.seq0_anchors.is_empty() {
                self.seq0_anchors.push(0);
            }
        }
    }

    /// Génération C1 avec prefix reuse + prompt-lookup speculative (E20).
    pub fn generate_lookup(
        &mut self,
        messages: &[(String, String)],
        params: &GenParams,
        abort: Arc<AtomicBool>,
        pause: Arc<AtomicBool>,
        max_draft_tokens: usize,
        on_delta: impl FnMut(&str) -> bool,
    ) -> Result<GenStats, LlamaError> {
        self.generate_lookup_with_tools(
            messages,
            &[],
            params,
            abort,
            pause,
            max_draft_tokens,
            on_delta,
        )
    }

    /// Variante de [`Self::generate_lookup`] qui transmet les définitions
    /// d'outils au template de chat.
    #[allow(clippy::too_many_arguments)] // Generation control knobs stay explicit at this FFI boundary.
    pub fn generate_lookup_with_tools(
        &mut self,
        messages: &[(String, String)],
        tools: &[serde_json::Value],
        params: &GenParams,
        abort: Arc<AtomicBool>,
        pause: Arc<AtomicBool>,
        max_draft_tokens: usize,
        mut on_delta: impl FnMut(&str) -> bool,
    ) -> Result<GenStats, LlamaError> {
        let n_draft = max_draft_tokens.max(1);
        const NGRAM_MIN: usize = 3;
        const NGRAM_MAX: usize = 8;

        self.abort.store(false, Ordering::SeqCst);
        let prompt = self.render_prompt(messages, tools)?;
        let prompt_tokens = self.tokenize(&prompt, false)?;
        let n_prompt = prompt_tokens.len();
        if n_prompt + params.max_tokens as usize + 8 > self.n_ctx_seq() as usize {
            return Err(LlamaError::prompt_too_long(
                n_prompt,
                self.n_ctx_seq(),
                params.max_tokens,
            ));
        }

        let prefix_hit = self.prepare_seq0_prefix(&prompt_tokens) as u32;
        self.prefill_seq0_from(&prompt_tokens, prefix_hit as usize)?;

        let smpl = Self::make_sampler(params);
        let vocab = unsafe { sys::llama_model_get_vocab(self.model.ptr) };
        let t_start = Instant::now();

        let mut generated = 0u32;
        let mut ttft_ms = f64::MAX;
        let mut draft_accepted = 0u32;
        let mut draft_proposed = 0u32;
        let mut draft_steps = 0u32;
        // Hybrid/recurrent models keep bounded state snapshots; arbitrary draft
        // rejection cannot safely rewind their native cache. Use plain decoding
        // while retaining the same model, template and sampling parameters.
        let speculative_cache_supported = unsafe {
            !sys::llama_model_is_recurrent(self.model.ptr)
                && !sys::llama_model_is_hybrid(self.model.ptr)
        };
        let mut draft_disabled = !speculative_cache_supported;
        let mut draft_disable_reason =
            (!speculative_cache_supported).then_some(DraftDisableReason::IncompatibleCache);
        let mut draft_verify_ms = 0.0;
        let mut draft_committed_tokens = 0u32;
        let mut plain_decode_ms = 0.0;
        let mut plain_decode_tokens = 0u32;
        let mut speculation_enabled = speculative_cache_supported;
        let mut haystack = prompt_tokens.clone();
        let mut utf8 = StreamingUtf8::default();

        let mut cur = unsafe { sys::llama_sampler_sample(smpl, self.ptr, -1) };
        let mut stopped = loop {
            if abort.load(Ordering::SeqCst) || self.abort.load(Ordering::SeqCst) {
                break StopReason::Aborted;
            }
            if pause.load(Ordering::SeqCst) {
                break StopReason::Paused;
            }
            if unsafe { sys::llama_vocab_is_eog(vocab, cur) } {
                break StopReason::Eog;
            }
            if generated >= params.max_tokens {
                break StopReason::MaxTokens;
            }
            if ttft_ms == f64::MAX {
                ttft_ms = t_start.elapsed().as_secs_f64() * 1000.0;
            }
            let piece = utf8.push(&self.token_to_bytes(cur));
            if !piece.is_empty() && !on_delta(&piece) {
                break StopReason::Aborted;
            }
            generated += 1;
            haystack.push(cur);

            let room = self.n_ctx_seq() as usize - self.seq0_tokens.len();
            let draft = if !speculation_enabled || room < 2 {
                Vec::new()
            } else {
                let max_draft = (room - 1).min(n_draft);
                let d = prompt_lookup_draft(&haystack, max_draft, NGRAM_MIN, NGRAM_MAX);
                if d.len() > max_draft {
                    d[..max_draft].to_vec()
                } else {
                    d
                }
            };

            if draft.is_empty() {
                let mut tok = cur;
                let batch = unsafe { sys::llama_batch_get_one(&mut tok, 1) };
                let decode_start = Instant::now();
                let rc = unsafe { sys::llama_decode(self.ptr, batch) };
                plain_decode_ms += decode_start.elapsed().as_secs_f64() * 1000.0;
                plain_decode_tokens += 1;
                if rc != 0 {
                    unsafe { sys::llama_sampler_free(smpl) };
                    return Err(LlamaError::Decode(rc));
                }
                self.seq0_tokens.push(cur);
                cur = unsafe { sys::llama_sampler_sample(smpl, self.ptr, -1) };
                continue;
            }

            // Decode : token courant + drafts (logits sur chaque position).
            draft_proposed += draft.len() as u32;
            let decode_pos = self.seq0_tokens.len() as sys::llama_pos;
            let n_batch_toks = 1 + draft.len();
            let mut batch = unsafe { sys::llama_batch_init(n_batch_toks as i32, 0, 1) };
            unsafe {
                Self::batch_add(&mut batch, cur, decode_pos, 0, true);
            }
            for (i, &d) in draft.iter().enumerate() {
                unsafe {
                    Self::batch_add(&mut batch, d, decode_pos + 1 + i as sys::llama_pos, 0, true);
                }
            }
            let verify_start = Instant::now();
            let rc = unsafe { sys::llama_decode(self.ptr, batch) };
            draft_verify_ms += verify_start.elapsed().as_secs_f64() * 1000.0;
            unsafe { sys::llama_batch_free(batch) };
            if rc != 0 {
                // Fallback : un token sans speculative (évite échec dur sur batch multi-logits).
                if let Err(error) = self.rebuild_seq0_memory() {
                    unsafe { sys::llama_sampler_free(smpl) };
                    return Err(error);
                }
                speculation_enabled = false;
                draft_disabled = true;
                draft_disable_reason = Some(DraftDisableReason::IncompatibleCache);
                let mut tok = cur;
                let batch = unsafe { sys::llama_batch_get_one(&mut tok, 1) };
                let rc = unsafe { sys::llama_decode(self.ptr, batch) };
                if rc != 0 {
                    unsafe { sys::llama_sampler_free(smpl) };
                    return Err(LlamaError::Decode(rc));
                }
                self.seq0_tokens.push(cur);
                cur = unsafe { sys::llama_sampler_sample(smpl, self.ptr, -1) };
                continue;
            }

            draft_steps += 1;
            self.seq0_tokens.push(cur);

            let mut accepted = 0usize;
            let mut next_cur = cur;
            for (i, &d) in draft.iter().enumerate() {
                let sampled = unsafe { sys::llama_sampler_sample(smpl, self.ptr, i as i32) };
                if sampled != d {
                    next_cur = sampled;
                    break;
                }
                if generated >= params.max_tokens {
                    next_cur = sampled;
                    break;
                }
                if abort.load(Ordering::SeqCst) || pause.load(Ordering::SeqCst) {
                    next_cur = sampled;
                    break;
                }
                if unsafe { sys::llama_vocab_is_eog(vocab, d) } {
                    let piece = utf8.push(&self.token_to_bytes(d));
                    if !piece.is_empty() {
                        let _ = on_delta(&piece);
                    }
                    generated += 1;
                    haystack.push(d);
                    self.seq0_tokens.push(d);
                    next_cur = d;
                    draft_accepted += 1;
                    accepted = draft.len(); // force trim path as EOG
                    break;
                }
                let piece = utf8.push(&self.token_to_bytes(d));
                if !piece.is_empty() && !on_delta(&piece) {
                    accepted += 1;
                    generated += 1;
                    haystack.push(d);
                    self.seq0_tokens.push(d);
                    draft_accepted += 1;
                    next_cur = d;
                    abort.store(true, Ordering::SeqCst);
                    break;
                }
                generated += 1;
                haystack.push(d);
                self.seq0_tokens.push(d);
                draft_accepted += 1;
                accepted += 1;
                if i + 1 == draft.len() {
                    next_cur =
                        unsafe { sys::llama_sampler_sample(smpl, self.ptr, draft.len() as i32) };
                }
            }

            // Rejette le surplus de KV après le premier mismatch.
            if accepted < draft.len() {
                let keep = self.seq0_tokens.len() as sys::llama_pos;
                let mem = unsafe { sys::llama_get_memory(self.ptr) };
                if !unsafe { sys::llama_memory_seq_rm(mem, 0, keep, -1) } {
                    if let Err(error) = self.rebuild_seq0_memory() {
                        unsafe { sys::llama_sampler_free(smpl) };
                        return Err(error);
                    }
                    speculation_enabled = false;
                    draft_disabled = true;
                    draft_disable_reason = Some(DraftDisableReason::IncompatibleCache);
                }
            }

            cur = next_cur;
            if abort.load(Ordering::SeqCst) {
                break StopReason::Aborted;
            }
            if pause.load(Ordering::SeqCst) {
                break StopReason::Paused;
            }
            draft_committed_tokens += accepted as u32 + 1;
            let plain_ms_per_token =
                (plain_decode_tokens > 0).then(|| plain_decode_ms / f64::from(plain_decode_tokens));
            if let Some(reason) = speculation_disable_reason(
                draft_steps,
                draft_accepted,
                draft_proposed,
                draft_verify_ms,
                draft_committed_tokens,
                plain_ms_per_token,
            ) {
                speculation_enabled = false;
                draft_disabled = true;
                draft_disable_reason = Some(reason);
            }
        };

        unsafe { sys::llama_sampler_free(smpl) };
        self.trim_seq0_to_prompt(n_prompt);

        if matches!(stopped, StopReason::Eog | StopReason::MaxTokens) {
            let tail = utf8.finish();
            if !tail.is_empty() && !on_delta(&tail) {
                stopped = StopReason::Aborted;
            }
        }

        let total = t_start.elapsed().as_secs_f64();
        let ttft = if ttft_ms == f64::MAX {
            total * 1000.0
        } else {
            ttft_ms
        };
        let decode_s = (total - ttft / 1000.0).max(1e-6);
        Ok(GenStats {
            prompt_tokens: n_prompt as u32,
            generated_tokens: generated,
            ttft_ms: ttft,
            tok_s: generated as f64 / decode_s,
            stopped,
            prefix_hit_tokens: prefix_hit,
            draft_accepted,
            draft_proposed,
            draft_steps,
            draft_disabled,
            draft_disable_reason,
            draft_verify_ms,
        })
    }

    /// Budget de tokens par séquence (n_ctx / n_seq_max).
    fn n_ctx_seq(&self) -> u32 {
        (self.n_ctx / self.n_seq_max.max(1)).max(1)
    }

    unsafe fn batch_add(
        batch: &mut sys::llama_batch,
        token: sys::llama_token,
        pos: sys::llama_pos,
        seq_id: sys::llama_seq_id,
        logits: bool,
    ) {
        let i = batch.n_tokens as usize;
        *batch.token.add(i) = token;
        *batch.pos.add(i) = pos;
        *batch.n_seq_id.add(i) = 1;
        *(*batch.seq_id.add(i)) = seq_id;
        *batch.logits.add(i) = i8::from(logits);
        batch.n_tokens += 1;
    }

    fn make_sampler(params: &GenParams) -> *mut sys::llama_sampler {
        let sparams = unsafe { sys::llama_sampler_chain_default_params() };
        let smpl = unsafe { sys::llama_sampler_chain_init(sparams) };
        unsafe {
            sys::llama_sampler_chain_add(smpl, sys::llama_sampler_init_top_p(params.top_p, 1));
            sys::llama_sampler_chain_add(smpl, sys::llama_sampler_init_temp(params.temperature));
            sys::llama_sampler_chain_add(smpl, sys::llama_sampler_init_dist(params.seed));
        }
        smpl
    }

    /// Continuous batching (P5.1) : un seul `llama_decode` par pas de token
    /// pour jusqu'à `n_seq_max` séquences. `on_delta(i, piece)` pour le job `i`.
    pub fn generate_batch(
        &mut self,
        items: &[BatchItem],
        on_delta: impl FnMut(usize, &str) -> bool,
    ) -> Vec<Result<GenStats, LlamaError>> {
        self.generate_batch_admit(items, || None, |_| {}, on_delta)
    }

    /// Comme [`generate_batch`], mais `admit()` est appelé entre les pas de
    /// decode : un job chat/agent arrivé en cours de génération peut rejoindre
    /// le même `llama_decode` (parallélisme réel sur le GPU).
    ///
    /// Si un job admis échoue avant d'occuper un slot (tokenize / prompt trop
    /// long), `on_reject(err)` est appelé : l'appelant doit finaliser ce job
    /// hors du vecteur de résultats (qui ne contient que les items initiaux
    /// + les admits réellement démarrés).
    pub fn generate_batch_admit(
        &mut self,
        items: &[BatchItem],
        mut admit: impl FnMut() -> Option<BatchItem>,
        mut on_reject: impl FnMut(LlamaError),
        mut on_delta: impl FnMut(usize, &str) -> bool,
    ) -> Vec<Result<GenStats, LlamaError>> {
        let n = items.len();
        let mut out: Vec<Result<GenStats, LlamaError>> =
            (0..n).map(|_| Err(LlamaError::Decode(-1))).collect();
        if n == 0 {
            return out;
        }
        if n as u32 > self.n_seq_max {
            out.fill(Err(LlamaError::Decode(-2)));
            return out;
        }

        struct Slot {
            utf8: StreamingUtf8,
            seq_id: sys::llama_seq_id,
            prompt_n: u32,
            generated: u32,
            max_tokens: u32,
            pos: sys::llama_pos,
            last: sys::llama_token,
            smpl: *mut sys::llama_sampler,
            abort: Arc<AtomicBool>,
            pause: Arc<AtomicBool>,
            done: Option<StopReason>,
            failed: bool,
            ttft_ms: f64,
            t_start: Instant,
            t_done: Option<Instant>,
        }

        impl Slot {
            fn finish(&mut self, reason: StopReason) {
                if self.done.is_none() {
                    self.t_done = Some(Instant::now());
                    self.done = Some(reason);
                }
            }
        }

        let vocab = unsafe { sys::llama_model_get_vocab(self.model.ptr) };
        let mut slots: Vec<Slot> = Vec::with_capacity(self.n_seq_max as usize);
        let mut prompts: Vec<Vec<sys::llama_token>> = Vec::with_capacity(self.n_seq_max as usize);

        for (i, item) in items.iter().enumerate() {
            match self
                .render_prompt(&item.messages, &item.tools)
                .and_then(|p| self.tokenize(&p, false))
            {
                Ok(toks) => {
                    if toks.len() + item.params.max_tokens as usize + 8 > self.n_ctx_seq() as usize
                    {
                        out[i] = Err(LlamaError::prompt_too_long(
                            toks.len(),
                            self.n_ctx_seq(),
                            item.params.max_tokens,
                        ));
                        prompts.push(Vec::new());
                        continue;
                    }
                    prompts.push(toks);
                    slots.push(Slot {
                        utf8: StreamingUtf8::default(),
                        seq_id: i as sys::llama_seq_id,
                        prompt_n: 0,
                        generated: 0,
                        max_tokens: item.params.max_tokens,
                        pos: 0,
                        last: 0,
                        smpl: Self::make_sampler(&item.params),
                        abort: item.abort.clone(),
                        pause: item.pause.clone(),
                        done: None,
                        failed: false,
                        ttft_ms: f64::MAX,
                        t_start: Instant::now(),
                        t_done: None,
                    });
                }
                Err(e) => {
                    out[i] = Err(e);
                    prompts.push(Vec::new());
                }
            }
        }

        if slots.is_empty() {
            return out;
        }

        unsafe {
            let mem = sys::llama_get_memory(self.ptr);
            sys::llama_memory_clear(mem, true);
        }
        self.seq0_tokens.clear();

        let mut batch =
            unsafe { sys::llama_batch_init(self.n_batch as i32, 0, self.n_seq_max as i32) };

        let prefill_slot = |slf: &mut Self,
                            batch: &mut sys::llama_batch,
                            slots: &mut [Slot],
                            prompts: &[Vec<sys::llama_token>],
                            si: usize|
         -> Result<(), LlamaError> {
            let seq = slots[si].seq_id;
            let toks = &prompts[seq as usize];
            let mut off = 0usize;
            let mut last_logit = 0i32;
            while off < toks.len() {
                batch.n_tokens = 0;
                let take = (toks.len() - off).min(slf.n_batch as usize);
                for j in 0..take {
                    let is_last = off + j + 1 == toks.len();
                    let logit_i = batch.n_tokens;
                    unsafe {
                        Self::batch_add(
                            batch,
                            toks[off + j],
                            (off + j) as sys::llama_pos,
                            seq,
                            is_last,
                        );
                    }
                    if is_last {
                        last_logit = logit_i;
                    }
                }
                let rc = unsafe { sys::llama_decode(slf.ptr, *batch) };
                if rc != 0 {
                    return Err(LlamaError::Decode(rc));
                }
                off += take;
            }
            slots[si].prompt_n = toks.len() as u32;
            slots[si].pos = toks.len() as sys::llama_pos;
            slots[si].last =
                unsafe { sys::llama_sampler_sample(slots[si].smpl, slf.ptr, last_logit) };
            Ok(())
        };

        // Prefill initial (toutes les séquences).
        for si in 0..slots.len() {
            if let Err(e) = prefill_slot(self, &mut batch, &mut slots, &prompts, si) {
                for slot in &mut slots {
                    if slot.done.is_none() {
                        out[slot.seq_id as usize] = Err(e.clone());
                        slot.finish(StopReason::Aborted);
                    }
                }
                for slot in &slots {
                    unsafe { sys::llama_sampler_free(slot.smpl) };
                }
                unsafe { sys::llama_batch_free(batch) };
                return out;
            }
        }

        let try_admit = |slf: &mut Self,
                         batch: &mut sys::llama_batch,
                         slots: &mut Vec<Slot>,
                         prompts: &mut Vec<Vec<sys::llama_token>>,
                         out: &mut Vec<Result<GenStats, LlamaError>>,
                         admit: &mut dyn FnMut() -> Option<BatchItem>,
                         on_reject: &mut dyn FnMut(LlamaError)| {
            // Capacité GPU = nombre de slots (y compris terminés : pas de
            // réutilisation de seq_id / KV dans ce tour).
            while (slots.len() as u32) < slf.n_seq_max {
                let Some(item) = admit() else {
                    break;
                };
                let idx = out.len();
                if idx as u32 >= slf.n_seq_max {
                    on_reject(LlamaError::Decode(-2));
                    break;
                }
                match slf
                    .render_prompt(&item.messages, &item.tools)
                    .and_then(|p| slf.tokenize(&p, false))
                {
                    Ok(toks)
                        if toks.len() + item.params.max_tokens as usize + 8
                            <= slf.n_ctx_seq() as usize =>
                    {
                        out.push(Err(LlamaError::Decode(-1)));
                        prompts.push(toks);
                        slots.push(Slot {
                            utf8: StreamingUtf8::default(),
                            seq_id: idx as sys::llama_seq_id,
                            prompt_n: 0,
                            generated: 0,
                            max_tokens: item.params.max_tokens,
                            pos: 0,
                            last: 0,
                            smpl: Self::make_sampler(&item.params),
                            abort: item.abort.clone(),
                            pause: item.pause.clone(),
                            done: None,
                            failed: false,
                            ttft_ms: f64::MAX,
                            t_start: Instant::now(),
                            t_done: None,
                        });
                        let si = slots.len() - 1;
                        if let Err(e) = prefill_slot(slf, batch, slots, prompts, si) {
                            out[idx] = Err(e);
                            slots[si].failed = true;
                            slots[si].finish(StopReason::Aborted);
                        } else {
                            eprintln!(
                                "[llama] admit seq={idx} ({} actifs)",
                                slots.iter().filter(|s| s.done.is_none()).count()
                            );
                        }
                    }
                    Ok(toks) => {
                        on_reject(LlamaError::prompt_too_long(
                            toks.len(),
                            slf.n_ctx_seq(),
                            item.params.max_tokens,
                        ));
                    }
                    Err(e) => {
                        on_reject(e);
                    }
                }
            }
        };

        try_admit(
            self,
            &mut batch,
            &mut slots,
            &mut prompts,
            &mut out,
            &mut admit,
            &mut on_reject,
        );

        loop {
            let mut any_active = false;
            for slot in &mut slots {
                if slot.done.is_some() {
                    continue;
                }
                if slot.abort.load(Ordering::SeqCst) {
                    slot.finish(StopReason::Aborted);
                    continue;
                }
                if slot.pause.load(Ordering::SeqCst) {
                    slot.finish(StopReason::Paused);
                    continue;
                }
                if unsafe { sys::llama_vocab_is_eog(vocab, slot.last) } {
                    slot.finish(StopReason::Eog);
                    continue;
                }
                if slot.generated >= slot.max_tokens {
                    slot.finish(StopReason::MaxTokens);
                    continue;
                }
                if slot.ttft_ms == f64::MAX {
                    slot.ttft_ms = slot.t_start.elapsed().as_secs_f64() * 1000.0;
                }
                let piece = slot.utf8.push(&self.token_to_bytes(slot.last));
                if !piece.is_empty() && !on_delta(slot.seq_id as usize, &piece) {
                    slot.finish(StopReason::Aborted);
                    continue;
                }
                slot.generated += 1;
                any_active = true;
            }

            try_admit(
                self,
                &mut batch,
                &mut slots,
                &mut prompts,
                &mut out,
                &mut admit,
                &mut on_reject,
            );

            // Un slot tout juste admis a déjà un `last` (prefill) mais
            // generated==0 : le prochain tour émettra son premier delta.
            if !any_active && slots.iter().all(|s| s.done.is_some()) {
                break;
            }
            if !any_active {
                // Seulement des slots admis ce tour — continuer pour émettre.
                if slots.iter().any(|s| s.done.is_none()) {
                    continue;
                }
                break;
            }

            batch.n_tokens = 0;
            let mut order: Vec<usize> = Vec::new();
            for (k, slot) in slots.iter().enumerate() {
                if slot.done.is_some() {
                    continue;
                }
                unsafe {
                    Self::batch_add(&mut batch, slot.last, slot.pos, slot.seq_id, true);
                }
                order.push(k);
            }
            if order.is_empty() {
                break;
            }
            let rc = unsafe { sys::llama_decode(self.ptr, batch) };
            if rc != 0 {
                for k in order {
                    if slots[k].done.is_none() {
                        out[slots[k].seq_id as usize] = Err(LlamaError::Decode(rc));
                        slots[k].failed = true;
                        slots[k].finish(StopReason::Aborted);
                    }
                }
                break;
            }
            for (logit_i, &k) in order.iter().enumerate() {
                let slot = &mut slots[k];
                slot.last =
                    unsafe { sys::llama_sampler_sample(slot.smpl, self.ptr, logit_i as i32) };
                slot.pos += 1;
            }
        }

        for mut slot in slots {
            let idx = slot.seq_id as usize;
            // Decode(-1) is both a real native error and the initial placeholder.
            // Keep failure state separate so an actual error is never made OK.
            if !slot.failed {
                // Never emit a buffered tail after cancellation or pause.
                if matches!(slot.done, Some(StopReason::Eog | StopReason::MaxTokens)) {
                    let tail = slot.utf8.finish();
                    if !tail.is_empty() && !on_delta(idx, &tail) {
                        slot.done = Some(StopReason::Aborted);
                    }
                }
                let total = slot
                    .t_done
                    .unwrap_or_else(Instant::now)
                    .saturating_duration_since(slot.t_start)
                    .as_secs_f64();
                let ttft = if slot.ttft_ms == f64::MAX {
                    total * 1000.0
                } else {
                    slot.ttft_ms
                };
                let decode_s = (total - ttft / 1000.0).max(1e-6);
                out[idx] = Ok(GenStats {
                    prompt_tokens: slot.prompt_n,
                    generated_tokens: slot.generated,
                    ttft_ms: ttft,
                    tok_s: slot.generated as f64 / decode_s,
                    stopped: slot.done.unwrap_or(StopReason::Eog),
                    prefix_hit_tokens: 0,
                    draft_accepted: 0,
                    draft_proposed: 0,
                    draft_steps: 0,
                    draft_disabled: false,
                    draft_disable_reason: None,
                    draft_verify_ms: 0.0,
                });
            }
            unsafe { sys::llama_sampler_free(slot.smpl) };
        }
        unsafe { sys::llama_batch_free(batch) };
        out
    }

    /// Calcule l'embedding d'un texte (contexte créé avec `embeddings=true`).
    ///
    /// Retourne le vecteur poolé (mean) normalisé L2, dimension
    /// `n_embd_out` du modèle.
    ///
    /// Prefill découpé par `min(n_batch, n_ubatch)` : `llama_batch` assert si
    /// `n > n_batch`, et `LLAMA_POOLING_TYPE_MEAN` est **local à l'ubatch**
    /// (écrase `embd_seq`). On accumule donc une moyenne pondérée par chunk.
    pub fn embed(&mut self, text: &str) -> Result<Vec<f32>, LlamaError> {
        let mut tokens = self.tokenize(text, true)?;
        if tokens.is_empty() {
            return Err(LlamaError::Tokenize);
        }
        if tokens.len() as u32 > self.n_ctx {
            tokens.truncate(self.n_ctx as usize);
        }
        let n = tokens.len();
        unsafe {
            let mem = sys::llama_get_memory(self.ptr);
            sys::llama_memory_clear(mem, true);
        }
        let dim = unsafe { sys::llama_model_n_embd_out(self.model.ptr) } as usize;
        let chunk = (unsafe { sys::llama_n_ubatch(self.ptr) })
            .min(self.n_batch)
            .max(1) as usize;
        let mut acc = vec![0.0f32; dim];
        let mut batch = unsafe { sys::llama_batch_init(chunk as i32, 0, 1) };
        let mut off = 0usize;
        while off < n {
            batch.n_tokens = 0;
            let take = (n - off).min(chunk);
            for j in 0..take {
                unsafe {
                    Self::batch_add(
                        &mut batch,
                        tokens[off + j],
                        (off + j) as sys::llama_pos,
                        0,
                        true,
                    );
                }
            }
            let rc = unsafe { sys::llama_decode(self.ptr, batch) };
            if rc != 0 {
                unsafe { sys::llama_batch_free(batch) };
                return Err(LlamaError::Decode(rc));
            }
            let Some(pooled) = self.pooled_seq_embedding(dim) else {
                unsafe { sys::llama_batch_free(batch) };
                return Err(LlamaError::Decode(-1));
            };
            accumulate_pooled_chunk(&mut acc, &pooled, take);
            off += take;
        }
        unsafe { sys::llama_batch_free(batch) };
        Ok(finish_mean_pool(acc, n))
    }

    /// Embedding poolé de seq 0 après le dernier decode (MEAN écrit `embd_seq`).
    fn pooled_seq_embedding(&self, dim: usize) -> Option<Vec<f32>> {
        let ptr = unsafe { sys::llama_get_embeddings_seq(self.ptr, 0) };
        let ptr = if ptr.is_null() {
            unsafe { sys::llama_get_embeddings(self.ptr) }
        } else {
            ptr
        };
        if ptr.is_null() {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(ptr, dim) }.to_vec())
    }

    /// Dimension des embeddings du modèle.
    pub fn embed_dim(&self) -> usize {
        unsafe { sys::llama_model_n_embd_out(self.model.ptr) as usize }
    }
}

/// Qwen3/3.5 hybrid thinking: le chat template ouvre souvent un bloc `<think>`
/// par défaut. Sans `enable_thinking=false` (non exposé par l'API C llama),
/// on préremplit une fermeture vide pour forcer la réponse utile.
fn suppress_hybrid_thinking(prompt: &str, template: &str) -> String {
    let tmpl_l = template.to_ascii_lowercase();
    // `enable_thinking` is also a configuration variable in Gemma 4's native
    // channel template. It must not by itself trigger the Qwen `<think>`
    // prefill, otherwise Gemma receives a foreign control block and can loop
    // on `<|channel>thought` without ever emitting a tool call.
    let hybrid = tmpl_l.contains("<think>")
        || tmpl_l.contains("</think>");
    if !hybrid {
        return prompt.to_string();
    }
    let trimmed = prompt.trim_end();
    // Déjà prérempli / tour assistant déjà clos
    if trimmed.contains("</think>") {
        return prompt.to_string();
    }
    let open = "<think>";
    if trimmed.ends_with(open) || trimmed.ends_with("<think>\n") {
        return format!("{trimmed}\n</think>\n\n");
    }
    format!("{trimmed}{open}\n\n</think>\n\n")
}

/// Ajoute `n_tokens * mean_chunk` (MEAN llama.cpp = moyenne du chunk courant).
fn accumulate_pooled_chunk(acc: &mut [f32], chunk: &[f32], n_tokens: usize) {
    let w = n_tokens as f32;
    for (a, &x) in acc.iter_mut().zip(chunk.iter()) {
        *a += x * w;
    }
}

fn finish_mean_pool(mut acc: Vec<f32>, n_tokens: usize) -> Vec<f32> {
    if n_tokens > 0 {
        let inv = 1.0 / n_tokens as f32;
        for a in &mut acc {
            *a *= inv;
        }
    }
    l2_normalize(acc)
}

/// Normalisation L2 (pour similarité cosinus).
fn l2_normalize(v: Vec<f32>) -> Vec<f32> {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.into_iter().map(|x| x / norm).collect()
    } else {
        v
    }
}

impl Drop for LlamaContext {
    fn drop(&mut self) {
        #[cfg(feature = "mtmd")]
        if let Some(mtmd) = self.mtmd.take() {
            unsafe { sys::mtmd_free(mtmd) };
        }
        unsafe { sys::llama_free(self.ptr) };
    }
}

#[cfg(test)]
mod tests {
    use super::{
        accumulate_pooled_chunk, common_prefix_len, finish_mean_pool, l2_normalize,
        prompt_lookup_draft, semantic_prefix_len, speculation_disable_reason, BatchItem,
        suppress_hybrid_thinking, DraftDisableReason, GenParams, KvType, LlamaError, StopReason,
    };
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn paused_is_not_aborted() {
        assert_ne!(StopReason::Paused, StopReason::Aborted);
        let item = BatchItem {
            messages: vec![],
            tools: vec![],
            params: GenParams {
                max_tokens: 8,
                temperature: 0.7,
                top_p: 0.9,
                seed: 1,
            },
            abort: Arc::new(AtomicBool::new(false)),
            pause: Arc::new(AtomicBool::new(true)),
        };
        assert!(item.pause.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!item.abort.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn split_mean_matches_full_sequence_mean() {
        // Two decode chunks: 3 tokens then 1 — last-chunk-only would keep [4,4].
        let chunk_a = vec![1.0f32, 0.0];
        let chunk_b = vec![4.0f32, 4.0];
        let mut acc = vec![0.0f32; 2];
        accumulate_pooled_chunk(&mut acc, &chunk_a, 3);
        accumulate_pooled_chunk(&mut acc, &chunk_b, 1);
        let got = finish_mean_pool(acc, 4);
        let want = l2_normalize(vec![1.75, 1.0]);
        assert_eq!(got, want);
    }

    #[test]
    fn single_chunk_mean_is_just_l2() {
        let chunk = vec![3.0f32, 4.0];
        let mut acc = vec![0.0f32; 2];
        accumulate_pooled_chunk(&mut acc, &chunk, 5);
        assert_eq!(finish_mean_pool(acc, 5), l2_normalize(chunk));
    }

    #[test]
    fn common_prefix_len_basic() {
        assert_eq!(common_prefix_len(&[1, 2, 3], &[1, 2, 9]), 2);
        assert_eq!(common_prefix_len(&[1], &[2]), 0);
        assert_eq!(common_prefix_len(&[], &[1]), 0);
        assert_eq!(common_prefix_len(&[1, 2], &[1, 2, 3]), 2);
    }

    #[test]
    fn prompt_lookup_copies_following_tokens() {
        // Document: [10,20,30,40,50] then later the model starts repeating from 20,30
        let hay = vec![10, 20, 30, 40, 50, 99, 20, 30];
        let draft = prompt_lookup_draft(&hay, 3, 2, 4);
        assert_eq!(draft, vec![40, 50, 99]);
    }

    #[test]
    fn prompt_lookup_empty_without_match() {
        let hay = vec![1, 2, 3, 4, 5];
        assert!(prompt_lookup_draft(&hay, 8, 3, 5).is_empty());
    }

    #[test]
    fn speculation_health_requires_evidence_and_reports_its_cause() {
        assert_eq!(
            speculation_disable_reason(3, 0, 12, 10.0, 3, Some(1.0)),
            None
        );
        assert_eq!(
            speculation_disable_reason(4, 1, 12, 10.0, 5, Some(1.0)),
            Some(DraftDisableReason::LowAcceptance)
        );
        assert_eq!(
            speculation_disable_reason(4, 12, 12, 100.0, 12, Some(5.0)),
            Some(DraftDisableReason::SlowerThanStandard)
        );
    }

    #[test]
    fn semantic_prefix_snaps_on_anchor() {
        let prev: Vec<i32> = (0..12).collect();
        let mut next = prev.clone();
        next[10] = 99;
        let anchors = vec![0, 6];
        assert_eq!(semantic_prefix_len(&prev, &next, &anchors), 6);
    }

    #[test]
    fn gemma4_channel_template_does_not_receive_qwen_think_prefill() {
        let template = include_str!("../fixtures/gemma4-e4b-chat-template.jinja");
        let prompt = "<|turn>model\n";
        let rendered = suppress_hybrid_thinking(prompt, template);
        assert_eq!(rendered, prompt);
        assert!(!rendered.contains("<think>"));
    }

    #[test]
    fn kv_type_q8_halves_bytes() {
        assert!((KvType::Q8_0.bytes_factor() - 0.5).abs() < f64::EPSILON);
        assert!((KvType::F16.bytes_factor() - 1.0).abs() < f64::EPSILON);
        assert_eq!(KvType::default_for(true, true), KvType::Q8_0);
        assert_eq!(KvType::default_for(false, true), KvType::F16);
    }

    #[test]
    fn vision_errors_are_explicit() {
        let err = LlamaError::VisionUnavailable;
        let msg = err.to_string();
        assert!(msg.contains("mmproj") || msg.contains("projecteur"));
        let err2 = LlamaError::Vision("bitmap".into());
        assert!(err2.to_string().contains("vision"));
    }
}
