//! Loads quantized GGUF models for on-demand local inference and releases model ownership after
//! each invocation.

use std::fs::File;
use std::path::PathBuf;

use candle_core::quantized::gguf_file;
use candle_core::{Device, Tensor};
use candle_transformers::generation::LogitsProcessor;
use candle_transformers::models::quantized_qwen2::ModelWeights as Qwen2Model;
use hf_hub::api::sync::Api;
use hf_hub::{Repo, RepoType};
use serde::{Deserialize, Serialize};
use tokenizers::Tokenizer;

use crate::error::{Error, Result};

pub const DEFAULT_MODEL_REPO: &str = "Qwen/Qwen2.5-0.5B-Instruct-GGUF";
pub const DEFAULT_MODEL_FILE: &str = "qwen2.5-0.5b-instruct-q4_k_m.gguf";
pub const DEFAULT_TOKENIZER_REPO: &str = "Qwen/Qwen2.5-0.5B-Instruct";
pub const DEFAULT_TOKENIZER_FILE: &str = "tokenizer.json";

/// The exact commits the default files are fetched from, and the SHA-256 each must have. The hub
/// library names a cached file by its ETag and never hashes it, and its cache is shared with
/// every other tool on the machine, so without these a moved branch or a replaced cache file
/// would be loaded as the model.
const DEFAULT_MODEL_REVISION: &str = "9217f5db79a29953eb74d5343926648285ec7e67";
const DEFAULT_MODEL_SHA256: &str =
    "74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db";
const DEFAULT_TOKENIZER_REVISION: &str = "7ae557604adf67be50417f59c2c2f167def9a775";
const DEFAULT_TOKENIZER_SHA256: &str =
    "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539";

/// The pinned commit and expected hash for `repo`/`file`, when it is one of the defaults. A
/// model the user configured themselves has no known hash and is fetched as before.
fn pin_for(repo: &str, file: &str) -> Option<(&'static str, &'static str)> {
    if repo == DEFAULT_MODEL_REPO && file == DEFAULT_MODEL_FILE {
        Some((DEFAULT_MODEL_REVISION, DEFAULT_MODEL_SHA256))
    } else if repo == DEFAULT_TOKENIZER_REPO && file == DEFAULT_TOKENIZER_FILE {
        Some((DEFAULT_TOKENIZER_REVISION, DEFAULT_TOKENIZER_SHA256))
    } else {
        None
    }
}

#[cfg(test)]
static HASH_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
static TEST_HASH_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn sha256_hex_reader<R: std::io::Read>(reader: &mut R) -> std::io::Result<String> {
    #[cfg(test)]
    HASH_RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[derive(Clone)]
struct VerifiedDescriptor {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: Option<std::time::SystemTime>,
    expected: String,
}

static VERIFIED: std::sync::Mutex<Vec<VerifiedDescriptor>> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn descriptor_identity(
    file: &File,
) -> std::io::Result<(u64, u64, u64, Option<std::time::SystemTime>)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino(), meta.len(), meta.modified().ok()))
}

#[cfg(windows)]
#[repr(C)]
struct FileTime {
    low_date_time: u32,
    high_date_time: u32,
}

#[cfg(windows)]
#[repr(C)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time: FileTime,
    last_access_time: FileTime,
    last_write_time: FileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[cfg(windows)]
unsafe extern "system" {
    fn GetFileInformationByHandle(
        hfile: isize,
        lpfileinformation: *mut ByHandleFileInformation,
    ) -> i32;
}

#[cfg(windows)]
fn descriptor_identity(
    file: &File,
) -> std::io::Result<(u64, u64, u64, Option<std::time::SystemTime>)> {
    use std::os::windows::io::AsRawHandle;
    let meta = file.metadata()?;
    let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
    let ok =
        unsafe { GetFileInformationByHandle(file.as_raw_handle() as isize, info.as_mut_ptr()) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    let dev = u64::from(info.volume_serial_number);
    let ino = (u64::from(info.file_index_high) << 32) | u64::from(info.file_index_low);
    Ok((dev, ino, meta.len(), meta.modified().ok()))
}

/// Hashes an already-open `File` descriptor against `expected` (caching verified `(dev, ino,
/// len, mtime)` descriptors) and rewinds it to 0 so the exact verified bytes are parsed without a
/// verify-then-reopen TOCTOU window in the shared HF cache.
fn verify_open_file_sha256(file: &mut File, path: &std::path::Path, expected: &str) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let (dev, ino, len, mtime) = descriptor_identity(file)
        .map_err(|e| Error::LocalLlm(format!("Failed to stat {}: {e}", path.display())))?;
    {
        let cache = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
        if cache.iter().any(|entry| {
            entry.dev == dev
                && entry.ino == ino
                && entry.len == len
                && entry.mtime == mtime
                && expected.eq_ignore_ascii_case(&entry.expected)
        }) {
            file.seek(SeekFrom::Start(0)).map_err(|e| {
                Error::LocalLlm(format!("Failed to rewind {}: {e}", path.display()))
            })?;
            return Ok(());
        }
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| Error::LocalLlm(format!("Failed to seek {}: {e}", path.display())))?;
    let actual = sha256_hex_reader(file)
        .map_err(|e| Error::LocalLlm(format!("Failed to hash {}: {e}", path.display())))?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(Error::LocalLlm(format!(
            "{} does not match the expected SHA-256 (got {actual}); refusing to load it. \
             Delete the file to download it again.",
            path.display()
        )));
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| Error::LocalLlm(format!("Failed to rewind {}: {e}", path.display())))?;
    {
        let mut cache = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|entry| !(entry.dev == dev && entry.ino == ino));
        if cache.len() >= 32 {
            cache.remove(0);
        }
        cache.push(VerifiedDescriptor {
            dev,
            ino,
            len,
            mtime,
            expected: expected.to_string(),
        });
    }
    Ok(())
}

/// Fetches `file` from `repo` at the pinned commit when it is a default file.
/// Hash verification happens once on the opened descriptor in [`generate_oneshot`].
fn fetch_checked(api: &Api, repo: &str, file: &str, what: &str) -> Result<PathBuf> {
    let pin = pin_for(repo, file);
    let handle = match pin {
        Some((revision, _)) => api.repo(Repo::with_revision(
            repo.to_string(),
            RepoType::Model,
            revision.to_string(),
        )),
        None => api.repo(Repo::model(repo.to_string())),
    };
    let path = handle
        .get(file)
        .map_err(|e| Error::LocalLlm(format!("Failed to retrieve {what} {file}: {e}")))?;
    Ok(path)
}

/// Threads one inference may use. The model is tiny and naming is never urgent, so it must not
/// take the whole machine: unbounded, the tensor library fans out across every core.
const INFERENCE_THREADS: usize = 2;

/// Marks an error as "the model files could not be obtained" (offline, blocked, cache unwritable)
/// rather than a failed inference, so a caller can stop asking for a while instead of retrying
/// the download once per session.
const MODEL_UNAVAILABLE: &str = "model unavailable: ";

/// Whether `error` says the model files could not be obtained. See [`MODEL_UNAVAILABLE`].
pub fn is_model_unavailable(error: &Error) -> bool {
    matches!(error, Error::LocalLlm(message) if message.starts_with(MODEL_UNAVAILABLE))
}

/// Puts the calling thread below ordinary work. Inference is background housekeeping: it should
/// run in the gaps left by the agents and the UI, never compete with them.
fn lower_current_thread_priority() {
    // On Linux the nice value is per thread and `who == 0` means the calling thread.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    // On macOS `setpriority` on the process would demote the whole daemon, so use the thread's
    // quality-of-service class instead.
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
}

/// The small, low-priority pool every inference runs on. `None` if it could not be built, in
/// which case the caller runs inline rather than failing.
fn inference_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(INFERENCE_THREADS)
            .thread_name(|index| format!("repomon-naming-{index}"))
            .start_handler(|_| lower_current_thread_priority())
            .build()
            .ok()
    })
    .as_ref()
}

/// Configuration for local LLM inference tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalLlmConfig {
    pub model_repo: String,
    pub model_file: String,
    pub tokenizer_repo: String,
    pub tokenizer_file: String,
    pub temperature: f64,
    pub max_tokens: usize,
    pub enabled: bool,
}

impl Default for LocalLlmConfig {
    fn default() -> Self {
        Self {
            model_repo: DEFAULT_MODEL_REPO.to_string(),
            model_file: DEFAULT_MODEL_FILE.to_string(),
            tokenizer_repo: DEFAULT_TOKENIZER_REPO.to_string(),
            tokenizer_file: DEFAULT_TOKENIZER_FILE.to_string(),
            temperature: 0.0,
            max_tokens: 16,
            enabled: true,
        }
    }
}

/// Resolves model and tokenizer files from HuggingFace cache or downloads them if not present.
pub fn resolve_model_files(config: &LocalLlmConfig) -> Result<(PathBuf, PathBuf)> {
    let api = Api::new()
        .map_err(|e| Error::LocalLlm(format!("HF Hub API initialization failed: {e}")))?;
    let model_path = fetch_checked(&api, &config.model_repo, &config.model_file, "model weight")?;
    let tokenizer_path = fetch_checked(
        &api,
        &config.tokenizer_repo,
        &config.tokenizer_file,
        "tokenizer",
    )?;

    Ok((model_path, tokenizer_path))
}

/// Runs one inference with the configured GGUF model, releasing its weights when the call returns.
pub fn generate_oneshot(prompt: &str, config: Option<&LocalLlmConfig>) -> Result<String> {
    use std::io::Read;
    let default_cfg = LocalLlmConfig::default();
    let cfg = config.unwrap_or(&default_cfg);

    if !cfg.enabled {
        return Err(Error::LocalLlm("Local LLM subsystem is disabled".into()));
    }

    let (model_path, tokenizer_path) = resolve_model_files(cfg).map_err(|error| match error {
        Error::LocalLlm(message) => Error::LocalLlm(format!("{MODEL_UNAVAILABLE}{message}")),
        other => other,
    })?;
    let device = Device::Cpu;

    let mut file = File::open(&model_path).map_err(|e| {
        Error::LocalLlm(format!(
            "Failed to open model file at {}: {e}",
            model_path.display()
        ))
    })?;
    if let Some((_, expected)) = pin_for(&cfg.model_repo, &cfg.model_file) {
        verify_open_file_sha256(&mut file, &model_path, expected)?;
    }
    let content = gguf_file::Content::read(&mut file)
        .map_err(|e| Error::LocalLlm(format!("Failed to read GGUF content: {e}")))?;
    let mut model = Qwen2Model::from_gguf(content, &mut file, &device)
        .map_err(|e| Error::LocalLlm(format!("Failed to build Qwen2 model from GGUF: {e}")))?;

    let mut tok_file = File::open(&tokenizer_path).map_err(|e| {
        Error::LocalLlm(format!(
            "Failed to open tokenizer file at {}: {e}",
            tokenizer_path.display()
        ))
    })?;
    if let Some((_, expected)) = pin_for(&cfg.tokenizer_repo, &cfg.tokenizer_file) {
        verify_open_file_sha256(&mut tok_file, &tokenizer_path, expected)?;
    }
    let mut tok_bytes = Vec::new();
    tok_file
        .read_to_end(&mut tok_bytes)
        .map_err(|e| Error::LocalLlm(format!("Failed to read tokenizer: {e}")))?;
    let tokenizer = Tokenizer::from_bytes(&tok_bytes)
        .map_err(|e| Error::LocalLlm(format!("Failed to load tokenizer: {e}")))?;

    let tokens = tokenizer
        .encode(prompt, true)
        .map_err(|e| Error::LocalLlm(format!("Failed to tokenize prompt: {e}")))?;
    let prompt_tokens = tokens.get_ids().to_vec();
    if prompt_tokens.is_empty() {
        return Err(Error::LocalLlm("Prompt produced 0 tokens".into()));
    }

    let mut logits_processor = LogitsProcessor::new(
        299792458,
        if cfg.temperature > 0.0 {
            Some(cfg.temperature)
        } else {
            None
        },
        None,
    );

    let eos_token = tokenizer.token_to_id("<|im_end|>").unwrap_or(151645);
    let mut generated_tokens: Vec<u32> = Vec::new();

    let input = Tensor::new(&prompt_tokens[..], &device)
        .and_then(|t| t.unsqueeze(0))
        .map_err(|e| Error::LocalLlm(format!("Tensor creation failed: {e}")))?;

    let logits = model
        .forward(&input, 0)
        .and_then(|l| l.squeeze(0))
        .map_err(|e| Error::LocalLlm(format!("Initial model forward pass failed: {e}")))?;

    let mut next_token = logits_processor
        .sample(&logits)
        .map_err(|e| Error::LocalLlm(format!("Logits sampling failed: {e}")))?;

    for index in 0..cfg.max_tokens {
        if next_token == eos_token {
            break;
        }
        generated_tokens.push(next_token);

        let step_input = Tensor::new(&[next_token], &device)
            .and_then(|t| t.unsqueeze(0))
            .map_err(|e| Error::LocalLlm(format!("Step tensor creation failed: {e}")))?;

        let step_logits = model
            .forward(&step_input, prompt_tokens.len() + index)
            .and_then(|l| l.squeeze(0))
            .map_err(|e| Error::LocalLlm(format!("Step forward pass failed: {e}")))?;

        next_token = logits_processor
            .sample(&step_logits)
            .map_err(|e| Error::LocalLlm(format!("Step sampling failed: {e}")))?;
    }

    // Explicit drop ensures zero lingering GPU/CPU memory allocations:
    drop(model);

    let decoded = tokenizer
        .decode(&generated_tokens, false)
        .map_err(|e| Error::LocalLlm(format!("Failed to decode output tokens: {e}")))?;

    Ok(decoded.trim().to_string())
}

/// Sanitizes a raw LLM output into a clean, concise 2-4 word kebab-case slug.
pub fn sanitize_session_slug(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }

    let first_line = text.lines().find(|l| !l.trim().is_empty())?.trim();

    let cleaned = first_line
        .trim_matches(|c| c == '`' || c == '"' || c == '\'' || c == '#' || c == '*' || c == ':')
        .trim();

    let mut slug = String::with_capacity(cleaned.len());
    let mut prev_is_hyphen = true; // prevent leading hyphen

    for ch in cleaned.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_is_hyphen = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_' || ch == '/') && !prev_is_hyphen {
            slug.push('-');
            prev_is_hyphen = true;
        }
    }

    while slug.ends_with('-') {
        slug.pop();
    }

    if slug.len() < 2 {
        return None;
    }

    if slug.len() > 36 {
        if let Some(idx) = slug[..36].rfind('-') {
            slug.truncate(idx);
        } else {
            slug.truncate(36);
        }
    }

    if slug.len() >= 2 { Some(slug) } else { None }
}

/// Formats a user prompt into a ChatML session naming prompt.
pub fn format_naming_prompt(user_prompt: &str) -> String {
    // Truncate long prompts to first 400 characters to keep prompt small and fast
    // Cut on a character boundary: slicing at a fixed byte offset panics inside any multi-byte
    // character, which is every prompt not written in plain ASCII.
    let mut end = user_prompt.len().min(400);
    while !user_prompt.is_char_boundary(end) {
        end -= 1;
    }
    let sample = &user_prompt[..end];

    format!(
        "<|im_start|>system\nYou are a developer session namer. Convert the user request into a concise 2-4 word lowercase kebab-case slug (e.g. fix-auth-tokens, redesign-fleet-sidebar, add-mcp-tools). Output ONLY the slug without any other words.<|im_end|>\n<|im_start|>user\nTask: {sample}<|im_end|>\n<|im_start|>assistant\n"
    )
}

/// Generates a concise, meaningful session slug from a developer prompt using the local LLM.
pub fn generate_session_slug(user_prompt: &str) -> Result<String> {
    let prompt = format_naming_prompt(user_prompt);
    let cfg = LocalLlmConfig {
        max_tokens: 14,
        ..LocalLlmConfig::default()
    };

    // Run on the bounded pool: the tensor library parallelizes on whichever rayon pool it is
    // called from, so this caps the whole inference at `INFERENCE_THREADS` low-priority threads.
    let raw = match inference_pool() {
        Some(pool) => pool.install(|| generate_oneshot(&prompt, Some(&cfg))),
        None => generate_oneshot(&prompt, Some(&cfg)),
    }?;
    sanitize_session_slug(&raw).ok_or_else(|| {
        Error::LocalLlm(format!("Failed to parse clean slug from response: '{raw}'"))
    })
}

/// Asynchronously generates a session slug on a blocking threadpool.
pub async fn generate_session_slug_async(user_prompt: String) -> Result<String> {
    tokio::task::spawn_blocking(move || generate_session_slug(&user_prompt))
        .await
        .map_err(|e| Error::LocalLlm(format!("Local LLM spawn_blocking task panicked: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs the network: fetches the pinned tokenizer into a fresh cache and checks its hash.
    /// Run with `cargo test -p repomon-core --lib pinned_tokenizer -- --ignored`.
    #[test]
    #[ignore]
    fn pinned_tokenizer_downloads_and_matches_its_hash() {
        let cache = tempfile::tempdir().unwrap();
        let api = hf_hub::api::sync::ApiBuilder::new()
            .with_cache_dir(cache.path().to_path_buf())
            .build()
            .unwrap();
        let path = fetch_checked(
            &api,
            DEFAULT_TOKENIZER_REPO,
            DEFAULT_TOKENIZER_FILE,
            "tokenizer",
        )
        .unwrap();
        let mut file = File::open(&path).unwrap();
        verify_open_file_sha256(&mut file, &path, DEFAULT_TOKENIZER_SHA256).unwrap();
        assert!(path.to_string_lossy().contains(DEFAULT_TOKENIZER_REVISION));
    }

    #[test]
    fn only_the_default_files_are_pinned() {
        assert_eq!(
            pin_for(DEFAULT_MODEL_REPO, DEFAULT_MODEL_FILE),
            Some((DEFAULT_MODEL_REVISION, DEFAULT_MODEL_SHA256))
        );
        assert_eq!(
            pin_for(DEFAULT_TOKENIZER_REPO, DEFAULT_TOKENIZER_FILE),
            Some((DEFAULT_TOKENIZER_REVISION, DEFAULT_TOKENIZER_SHA256))
        );
        assert_eq!(pin_for(DEFAULT_MODEL_REPO, "other.gguf"), None);
        assert_eq!(pin_for("someone/else", DEFAULT_MODEL_FILE), None);
        for pinned in [DEFAULT_MODEL_REVISION, DEFAULT_TOKENIZER_REVISION] {
            assert_eq!(pinned.len(), 40);
        }
        for hash in [DEFAULT_MODEL_SHA256, DEFAULT_TOKENIZER_SHA256] {
            assert_eq!(hash.len(), 64);
        }
    }

    #[test]
    fn a_file_is_loaded_only_when_its_hash_matches_and_is_rechecked_when_it_changes() {
        let _guard = TEST_HASH_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weights.bin");
        std::fs::write(&path, b"abc").unwrap();
        // SHA-256 of "abc".
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        {
            let mut file = File::open(&path).unwrap();
            verify_open_file_sha256(&mut file, &path, abc).unwrap();
        }
        // Remembered: asking again does not fail.
        {
            let mut file = File::open(&path).unwrap();
            verify_open_file_sha256(&mut file, &path, abc).unwrap();
        }

        let wrong = "0000000000000000000000000000000000000000000000000000000000000000";
        let other = dir.path().join("other.bin");
        std::fs::write(&other, b"abc").unwrap();
        let mut other_file = File::open(&other).unwrap();
        let error = verify_open_file_sha256(&mut other_file, &other, wrong).unwrap_err();
        assert!(error.to_string().contains("SHA-256"), "{error}");

        // A replaced file is hashed again even though it passed before.
        std::fs::write(&path, b"replaced, and longer").unwrap();
        let mut replaced_file = File::open(&path).unwrap();
        assert!(verify_open_file_sha256(&mut replaced_file, &path, abc).is_err());
    }

    #[test]
    fn open_file_hash_is_cached_by_descriptor_identity_and_rehashed_on_change() {
        let _guard = TEST_HASH_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.bin");
        let payload = b"cached-payload-1234";
        std::fs::write(&path, payload).unwrap();
        let expected = sha256_hex_reader(&mut File::open(&path).unwrap()).unwrap();

        let original_mtime = filetime::FileTime::from_system_time(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
        );

        let before = HASH_RUNS.load(std::sync::atomic::Ordering::SeqCst);
        {
            let mut f1 = File::open(&path).unwrap();
            verify_open_file_sha256(&mut f1, &path, &expected).unwrap();
        }
        {
            let mut f2 = File::open(&path).unwrap();
            verify_open_file_sha256(&mut f2, &path, &expected).unwrap();
        }
        let after = HASH_RUNS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            after - before,
            1,
            "second open of unchanged descriptor must hit cache without rehashing"
        );

        // Atomic rename replacement with identical byte length and restored mtime changes the
        // inode (or descriptor identity) and must trigger a rehash and fail SHA-256 verification.
        let staged = dir.path().join("model.bin.tmp");
        let tampered = b"tampered-payload-99";
        assert_eq!(tampered.len(), payload.len());
        std::fs::write(&staged, tampered).unwrap();
        filetime::set_file_mtime(&staged, original_mtime).unwrap();
        std::fs::rename(&staged, &path).unwrap();

        let before_tamper = HASH_RUNS.load(std::sync::atomic::Ordering::SeqCst);
        let mut f3 = File::open(&path).unwrap();
        let err = verify_open_file_sha256(&mut f3, &path, &expected).unwrap_err();
        let after_tamper = HASH_RUNS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            after_tamper - before_tamper,
            1,
            "replaced file with same len and mtime must miss cache and rehash"
        );
        assert!(err.to_string().contains("SHA-256"), "{err}");
    }

    #[test]
    fn a_long_non_ascii_prompt_is_cut_on_a_character_boundary() {
        // 399 ASCII bytes, then a three-byte character straddling byte 400.
        let prompt = format!(
            "{}{}",
            "a".repeat(399),
            "\u{65e5}\u{672c}\u{8a9e}".repeat(40)
        );
        let formatted = format_naming_prompt(&prompt);
        assert!(formatted.contains(&"a".repeat(399)));
        assert!(
            !formatted.contains('\u{65e5}'),
            "the straddling character is dropped whole"
        );
        // Short prompts are passed through untouched.
        assert!(format_naming_prompt("fix login").contains("Task: fix login<|im_end|>"));
    }

    #[test]
    fn only_a_missing_model_reads_as_unavailable() {
        assert!(is_model_unavailable(&Error::LocalLlm(format!(
            "{MODEL_UNAVAILABLE}Failed to retrieve model weight x.gguf: request error"
        ))));
        assert!(!is_model_unavailable(&Error::LocalLlm(
            "Failed to parse clean slug from response: ''".into()
        )));
        assert!(!is_model_unavailable(&Error::Other(
            "model unavailable: no".into()
        )));
    }

    #[test]
    fn inference_runs_on_the_bounded_pool() {
        let pool = inference_pool().expect("the inference pool builds");
        assert_eq!(pool.current_num_threads(), INFERENCE_THREADS);
        // Work installed on the pool sees the pool's width, not the machine's.
        assert_eq!(pool.install(rayon::current_num_threads), INFERENCE_THREADS);
    }

    #[test]
    fn test_slug_sanitization() {
        assert_eq!(
            sanitize_session_slug("fix-auth-tokens"),
            Some("fix-auth-tokens".into())
        );
        assert_eq!(
            sanitize_session_slug("\"redesign-fleet-sidebar\""),
            Some("redesign-fleet-sidebar".into())
        );
        assert_eq!(
            sanitize_session_slug("`fix_login_flow`"),
            Some("fix-login-flow".into())
        );
        assert_eq!(
            sanitize_session_slug("Fix the desktop UI tab labels"),
            Some("fix-the-desktop-ui-tab-labels".into())
        );
        assert_eq!(
            sanitize_session_slug("  \n\nfix-claude-code\nSome explanation"),
            Some("fix-claude-code".into())
        );
        assert_eq!(sanitize_session_slug(""), None);
        assert_eq!(sanitize_session_slug("---"), None);
    }

    #[test]
    fn test_format_naming_prompt() {
        let p = format_naming_prompt("Add tests for local LLM");
        assert!(p.contains("<|im_start|>system"));
        assert!(p.contains("Task: Add tests for local LLM"));
        assert!(p.ends_with("<|im_start|>assistant\n"));
    }
}
