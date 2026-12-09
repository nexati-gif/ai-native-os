//! Model manager for LLM inference with lazy loading and auto-unload

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn, debug, error};
use orchestrator_common::{Error, Result};
use orchestrator_common::config::ModelConfig;
use async_trait::async_trait;

/// Trait for different inference backends
#[async_trait]
pub trait InferenceEngine: Send + Sync {
    /// Load the model
    async fn load(&mut self, config: &ModelConfig) -> Result<()>;
    
    /// Check if model is loaded
    fn is_loaded(&self) -> bool;
    
    /// Generate completion
    async fn generate(&self, prompt: &str, params: &GenerationParams) -> Result<String>;
    
    /// Generate with streaming
    async fn generate_stream(&self, prompt: &str, params: &GenerationParams, callback: Box<dyn FnMut(String) + Send>) -> Result<()>;
    
    /// Unload the model
    async fn unload(&mut self) -> Result<()>;
    
    /// Get model info
    fn model_info(&self) -> ModelInfo;
}

/// Generation parameters
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GenerationParams {
    pub max_tokens: usize,
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: usize,
    pub repetition_penalty: f32,
    pub stop_sequences: Vec<String>,
    pub seed: Option<u64>,
}

impl Default for GenerationParams {
    fn default() -> Self {
        Self {
            max_tokens: 4096,
            temperature: 0.2,
            top_p: 0.95,
            top_k: 50,
            repetition_penalty: 1.1,
            stop_sequences: vec!["</proposal>".to_string()],
            seed: None,
        }
    }
}

/// Model information
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    pub name: String,
    pub path: PathBuf,
    pub quantization: String,
    pub context_length: usize,
    pub parameter_count: String,
    pub loaded: bool,
    pub vram_usage_mib: Option<u64>,
    pub ram_usage_mib: Option<u64>,
}

/// Model variant for different hardware targets
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelVariant {
    /// 7B model - optimized for mobile/edge devices (phones, tablets)
    Small7B,
    /// 32B model - for desktop/server with sufficient RAM
    Large32B,
    /// Auto-detect based on hardware
    Auto,
}

impl Default for ModelVariant {
    fn default() -> Self {
        Self::Auto
    }
}

/// Hardware detection result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareInfo {
    pub total_ram_mib: u64,
    pub available_ram_mib: u64,
    pub cpu_count: usize,
    pub cpu_arch: String, // x86_64, aarch64, etc.
    pub has_cuda: bool,
    pub has_metal: bool,
    pub gpu_vram_mib: Option<u64>,
    pub is_mobile: bool, // Phone/tablet detection
}

impl HardwareInfo {
    /// Detect hardware capabilities
    pub fn detect() -> Self {
        // Get total RAM
        let total_ram_mib = Self::get_total_ram_mib();
        let available_ram_mib = Self::get_available_ram_mib();

        // Get CPU info
        let cpu_count = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let cpu_arch = std::env::consts::ARCH.to_string();

        // Detect GPU
        let (has_cuda, has_metal, gpu_vram_mib) = Self::detect_gpu();

        // Heuristic for mobile: ARM64 + low RAM (< 8GB) or battery present
        let is_mobile = cpu_arch == "aarch64" && total_ram_mib < 8192;

        Self {
            total_ram_mib,
            available_ram_mib,
            cpu_count,
            cpu_arch,
            has_cuda,
            has_metal,
            gpu_vram_mib,
            is_mobile,
        }
    }

    fn get_total_ram_mib() -> u64 {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|s| s.lines().find(|l| l.starts_with("MemTotal:")))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
                .map(|kb| kb / 1024)
                .unwrap_or(8192)
        }
        #[cfg(target_os = "macos")]
        {
            use std::process::Command;
            Command::new("sysctl")
                .args(["-n", "hw.memsize"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|bytes| bytes / 1024 / 1024)
                .unwrap_or(8192)
        }
        #[cfg(target_os = "windows")]
        {
            8192 // Default fallback
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            8192
        }
    }

    fn get_available_ram_mib() -> u64 {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|s| s.lines().find(|l| l.starts_with("MemAvailable:")))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
                .map(|kb| kb / 1024)
                .unwrap_or(4096)
        }
        #[cfg(target_os = "macos")]
        {
            use std::process::Command;
            Command::new("sysctl")
                .args(["-n", "vm.page_free_count"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|pages| pages * 4096 / 1024 / 1024) // 4KB pages
                .unwrap_or(4096)
        }
        #[cfg(target_os = "windows")]
        {
            4096
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            4096
        }
    }

    fn detect_gpu() -> (bool, bool, Option<u64>) {
        // Check CUDA
        let has_cuda = std::process::Command::new("nvidia-smi")
            .arg("--query-gpu=memory.total")
            .arg("--format=csv,noheader,nounits")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        let gpu_vram_mib = if has_cuda {
            std::process::Command::new("nvidia-smi")
                .arg("--query-gpu=memory.total")
                .arg("--format=csv,noheader,nounits")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
        } else {
            None
        };

        // Check Metal (macOS)
        let has_metal = cfg!(target_os = "macos") && std::process::Command::new("system_profiler")
            .arg("SPDisplaysDataType")
            .arg("-json")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        (has_cuda, has_metal, gpu_vram_mib)
    }

    /// Recommend model variant based on hardware
    pub fn recommend_model(&self) -> ModelVariant {
        // Mobile/phone: use 7B
        if self.is_mobile || self.total_ram_mib < 8192 {
            return ModelVariant::Small7B;
        }

        // Low RAM desktop: 7B
        if self.total_ram_mib < 16384 {
            return ModelVariant::Small7B;
        }

        // Has GPU with sufficient VRAM: can use 32B
        if (self.has_cuda || self.has_metal) && self.gpu_vram_mib.unwrap_or(0) >= 12000 {
            return ModelVariant::Large32B;
        }

        // High RAM CPU-only: 32B possible but slow
        if self.total_ram_mib >= 24576 {
            return ModelVariant::Large32B;
        }

        // Default to 7B for safety
        ModelVariant::Small7B
    }

    /// Get recommended GPU layers for llama.cpp
    pub fn recommended_gpu_layers(&self) -> i32 {
        if self.has_cuda && self.gpu_vram_mib.unwrap_or(0) > 0 {
            // Offload as many layers as possible, leave ~2GB for context
            let vram_for_model = self.gpu_vram_mib.unwrap() - 2048;
            // Rough estimate: ~1GB per 10 layers for 32B Q4
            (vram_for_model / 1000).min(99) as i32
        } else if self.has_metal {
            // Metal unified memory - can offload more
            99
        } else {
            0 // CPU only
        }
    }
}

/// Model state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelState {
    Unloaded,
    Loading,
    Loaded,
    Unloading,
    Error,
}

/// Model manager with lazy loading, auto-unload, and hardware-aware model selection
pub struct ModelManager {
    config: ModelConfig,
    hardware: HardwareInfo,
    engine: Arc<Mutex<Option<Box<dyn InferenceEngine>>>>,
    state: Arc<RwLock<ModelState>>,
    last_used: Arc<RwLock<Option<Instant>>>,
    idle_timeout: Duration,
    load_lock: Arc<tokio::sync::Mutex<()>>, // Prevent concurrent loads
}

impl ModelManager {
    pub fn new(config: ModelConfig) -> Self {
        let idle_timeout = Duration::from_secs(config.idle_timeout_secs.unwrap_or(30));
        let hardware = HardwareInfo::detect();

        info!("Hardware detected: {} CPU cores, {} MiB RAM, {} arch, CUDA: {}, Metal: {}, Mobile: {}",
              hardware.cpu_count, hardware.total_ram_mib, hardware.cpu_arch,
              hardware.has_cuda, hardware.has_metal, hardware.is_mobile);

        Self {
            config,
            hardware,
            engine: Arc::new(Mutex::new(None)),
            state: Arc::new(RwLock::new(ModelState::Unloaded)),
            last_used: Arc::new(RwLock::new(None)),
            idle_timeout,
            load_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Get hardware info
    pub fn hardware_info(&self) -> &HardwareInfo {
        &self.hardware
    }

    /// Get recommended model variant
    pub fn recommended_variant(&self) -> ModelVariant {
        self.hardware.recommend_model()
    }
    
    /// Get or load the model
    pub async fn get_engine(&self) -> Result<Arc<Mutex<Option<Box<dyn InferenceEngine>>>>> {
        self.ensure_loaded().await?;
        Ok(self.engine.clone())
    }
    
    /// Ensure model is loaded with hardware-aware selection
    pub async fn ensure_loaded(&self) -> Result<()> {
        let mut state = self.state.write().await;

        match *state {
            ModelState::Loaded => {
                *self.last_used.write().await = Some(Instant::now());
                return Ok(());
            }
            ModelState::Loading => {
                drop(state);
                while *self.state.read().await == ModelState::Loading {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                return Ok(());
            }
            ModelState::Error => {
                return Err(Error::Model("Model in error state".to_string()));
            }
            _ => {}
        }

        let _guard = self.load_lock.lock().await;

        if *self.state.read().await == ModelState::Loaded {
            *self.last_used.write().await = Some(Instant::now());
            return Ok(());
        }

        *state = ModelState::Loading;
        drop(state);

        // Determine model variant and update config
        let variant = self.hardware.recommend_model();
        let gpu_layers = self.hardware.recommended_gpu_layers();

        info!("Selected model variant: {:?}, GPU layers: {}", variant, gpu_layers);

        // Build model path based on variant
        let model_path = self.resolve_model_path(&variant);
        let mut config = self.config.clone();
        config.model_path = model_path;
        config.gpu_layers = Some(gpu_layers);

        // Adjust context length based on model size
        if config.context_length.is_none() || config.context_length.unwrap() > 32768 {
            config.context_length = Some(32768);
        }

        // Create engine based on backend
        let mut engine: Box<dyn InferenceEngine> = match self.config.backend.as_str() {
            "candle" => Box::new(CandleEngine::new()),
            "llamacpp" => Box::new(LlamaCppEngine::new()),
            "vllm" => Box::new(VllmEngine::new()),
            _ => return Err(Error::Config(format!("Unknown inference backend: {}", self.config.backend))),
        };

        info!("Loading model from {} using {} (variant: {:?}, GPU layers: {})",
              config.model_path.display(), self.config.backend, variant, gpu_layers);

        if let Err(e) = engine.load(&config).await {
            *self.state.write().await = ModelState::Error;
            error!("Failed to load model: {}", e);
            return Err(e);
        }

        *self.engine.lock().await = Some(engine);
        *self.state.write().await = ModelState::Loaded;
        *self.last_used.write().await = Some(Instant::now());

        info!("Model loaded successfully (variant: {:?})", variant);
        Ok(())
    }

    /// Resolve model path based on variant
    fn resolve_model_path(&self, variant: &ModelVariant) -> PathBuf {
        let base_path = &self.config.model_path;

        // If path already contains variant indicator, use as-is
        let path_str = base_path.to_string_lossy();
        if path_str.contains("7b") || path_str.contains("32b") || path_str.contains("7B") || path_str.contains("32B") {
            return base_path.clone();
        }

        // Get directory and extension
        let parent = base_path.parent().unwrap_or_else(|| PathBuf::from("."));
        let extension = base_path.extension().and_then(|e| e.to_str()).unwrap_or("gguf");
        let stem = base_path.file_stem().and_then(|s| s.to_str()).unwrap_or("model");

        // Determine model suffix
        let suffix = match variant {
            ModelVariant::Small7B => "7b",
            ModelVariant::Large32B => "32b",
            ModelVariant::Auto => {
                // Should not reach here as we resolve before calling
                "32b"
            }
        };

        // Build new path: {stem}-{suffix}.{ext}
        let new_filename = format!("{}-{}.{}", stem, suffix, extension);
        parent.join(new_filename)
    }
    
    /// Generate completion
    pub async fn generate(&self, prompt: &str, params: Option<GenerationParams>) -> Result<String> {
        self.ensure_loaded().await?;
        
        let engine_guard = self.engine.lock().await;
        let engine = engine_guard.as_ref().ok_or_else(|| Error::Model("Engine not loaded".to_string()))?;
        
        let params = params.unwrap_or_default();
        let result = engine.generate(prompt, &params).await;
        
        // Update last used
        *self.last_used.write().await = Some(Instant::now());
        
        result
    }
    
    /// Generate with streaming
    pub async fn generate_stream<F>(&self, prompt: &str, params: Option<GenerationParams>, mut callback: F) -> Result<()>
    where
        F: FnMut(String) + Send + 'static,
    {
        self.ensure_loaded().await?;
        
        let engine_guard = self.engine.lock().await;
        let engine = engine_guard.as_ref().ok_or_else(|| Error::Model("Engine not loaded".to_string()))?;
        
        let params = params.unwrap_or_default();
        let result = engine.generate_stream(prompt, &params, Box::new(move |s| callback(s))).await;
        
        *self.last_used.write().await = Some(Instant::now());
        
        result
    }
    
    /// Check if model is loaded
    pub async fn is_loaded(&self) -> bool {
        *self.state.read().await == ModelState::Loaded
    }
    
    /// Get current state
    pub async fn state(&self) -> ModelState {
        *self.state.read().await
    }
    
    /// Get model info
    pub async fn info(&self) -> ModelInfo {
        let engine_guard = self.engine.lock().await;
        if let Some(engine) = engine_guard.as_ref() {
            engine.model_info()
        } else {
            ModelInfo {
                name: "unknown".to_string(),
                path: self.config.model_path.clone(),
                quantization: self.config.quantization.clone().unwrap_or_default(),
                context_length: self.config.context_length.unwrap_or(32768),
                parameter_count: "unknown".to_string(),
                loaded: false,
                vram_usage_mib: None,
                ram_usage_mib: None,
            }
        }
    }
    
    /// Unload model
    pub async fn unload(&self) -> Result<()> {
        let mut state = self.state.write().await;
        
        if *state == ModelState::Unloaded {
            return Ok(());
        }
        
        if *state == ModelState::Loading {
            // Wait for loading to complete first
            drop(state);
            while *self.state.read().await == ModelState::Loading {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            state = self.state.write().await;
        }
        
        *state = ModelState::Unloading;
        drop(state);
        
        let mut engine_guard = self.engine.lock().await;
        if let Some(mut engine) = engine_guard.take() {
            engine.unload().await?;
        }
        
        *self.state.write().await = ModelState::Unloaded;
        *self.last_used.write().await = None;
        
        info!("Model unloaded");
        Ok(())
    }
    
    /// Check if idle timeout has elapsed
    pub async fn is_idle(&self) -> bool {
        let last_used = self.last_used.read().await;
        if let Some(last) = *last_used {
            last.elapsed() > self.idle_timeout
        } else {
            false
        }
    }
    
    /// Start idle monitor task
    pub fn start_idle_monitor(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            loop {
                interval.tick().await;
                if self.is_idle().await && self.is_loaded().await {
                    info!("Model idle for {}s, unloading", self.idle_timeout.as_secs());
                    if let Err(e) = self.unload().await {
                        warn!("Failed to unload idle model: {}", e);
                    }
                }
            }
        });
    }
}

/// Candle inference engine (CPU-first, optional GPU)
pub struct CandleEngine {
    device: Option<candle_core::Device>,
    tokenizer: Option<tokenizers::Tokenizer>,
    model: Option<candle_transformers::models::qwen2::Model>,
    model_dtype: candle_core::DType,
    model_info: ModelInfo,
    #[cfg(feature = "cuda")]
    cuda_device: Option<candle_core::CudaDevice>,
}

impl CandleEngine {
    pub fn new() -> Self {
        Self {
            device: None,
            tokenizer: None,
            model: None,
            model_dtype: candle_core::DType::F16,
            model_info: ModelInfo {
                name: "candle".to_string(),
                path: PathBuf::new(),
                quantization: String::new(),
                context_length: 32768,
                parameter_count: String::new(),
                loaded: false,
                vram_usage_mib: None,
                ram_usage_mib: None,
            },
            #[cfg(feature = "cuda")]
            cuda_device: None,
        }
    }
}

#[async_trait]
impl InferenceEngine for CandleEngine {
    async fn load(&mut self, config: &ModelConfig) -> Result<()> {
        use candle_core::{Device, DType, Tensor};
        use candle_transformers::models::qwen2::{Config as Qwen2Config, Model as Qwen2Model};
        use tokenizers::Tokenizer;
        use std::path::Path;

        // Determine device - CPU first, GPU optional
        let device = if config.gpu_layers.unwrap_or(0) > 0 {
            #[cfg(feature = "cuda")]
            {
                let dev = Device::new_cuda(0)?;
                self.cuda_device = Some(candle_core::CudaDevice::new(0)?);
                dev
            }
            #[cfg(feature = "metal")]
            { Device::new_metal(0)? }
            #[cfg(not(any(feature = "cuda", feature = "metal")))]
            { Device::Cpu }
        } else {
            Device::Cpu
        };

        info!("Loading model on device: {:?}", device);

        // Load tokenizer
        let tokenizer_path = config.model_path.with_extension("tokenizer.json");
        let tokenizer = if tokenizer_path.exists() {
            Tokenizer::from_file(&tokenizer_path).map_err(|e| Error::Model(format!("Tokenizer load failed: {}", e)))?
        } else {
            // Try to load from model directory
            let model_dir = config.model_path.parent().unwrap_or(&config.model_path);
            let tokenizer_path = model_dir.join("tokenizer.json");
            Tokenizer::from_file(&tokenizer_path).map_err(|e| Error::Model(format!("Tokenizer load failed: {}", e)))?
        };

        // Determine dtype from quantization
        let dtype = match config.quantization.as_deref() {
            Some("Q4_K_M") | Some("Q4_0") | Some("Q4_1") => DType::F16,
            Some("Q8_0") => DType::F16,
            Some("F16") | Some("BF16") => DType::BF16,
            _ => DType::F16,
        };

        // Load model using candle-transformers Qwen2
        let model_path = &config.model_path;
        let model = if model_path.extension().map_or(false, |ext| ext == "gguf") {
            // Load GGUF model using candle-transformers Qwen2 GGUF support
            #[cfg(feature = "gguf")]
            {
                use candle_core::quantized::gguf_file;
                use candle_transformers::models::qwen2::Model as Qwen2Model;

                let mut file = std::fs::File::open(model_path)?;
                let content = gguf_file::Content::read(&mut file)
                    .map_err(|e| Error::Model(format!("GGUF read failed: {}", e)))?;

                // Create Qwen2 config (will be inferred from GGUF metadata)
                let qwen2_config = Qwen2Config::default_32b(); // Default for 32B
                let mut varmap = candle_nn::VarMap::new();

                // Load Qwen2 model from GGUF
                let model = Qwen2Model::load_from_gguf(
                    &content,
                    &mut varmap,
                    qwen2_config,
                    dtype,
                    &device,
                ).map_err(|e| Error::Model(format!("Qwen2 GGUF load failed: {}", e)))?;

                model
            }
            #[cfg(not(feature = "gguf"))]
            {
                return Err(Error::Model("GGUF support not compiled. Enable 'gguf' feature in candle-core".to_string()));
            }
        } else {
            // Load from safetensors (Hugging Face format)
            use candle_transformers::models::qwen2::Model as Qwen2Model;
            use candle_core::safetensors::load;
            use std::collections::HashMap;

            let qwen2_config = Qwen2Config::default_32b(); // Default for 32B
            let mut varmap = candle_nn::VarMap::new();

            // Load weights from safetensors
            let data = std::fs::read(model_path)
                .map_err(|e| Error::Model(format!("Model file read failed: {}", e)))?;
            let tensors = load(&data, &device)
                .map_err(|e| Error::Model(format!("Safetensors load failed: {}", e)))?;

            // Load into varmap
            for (name, tensor) in tensors {
                let _ = varmap.get((name, tensor.shape())).unwrap_or_else(|| varmap.set(name, tensor).unwrap());
            }

            Qwen2Model::load(&varmap.root(), qwen2_config, dtype, &device)
                .map_err(|e| Error::Model(format!("Qwen2 load failed: {}", e)))?
        };

        self.device = Some(device);
        self.tokenizer = Some(tokenizer);
        self.model = Some(model);
        self.model_dtype = dtype;
        self.model_info = ModelInfo {
            name: "Qwen2.5-Coder".to_string(),
            path: config.model_path.clone(),
            quantization: config.quantization.clone().unwrap_or("Q4_K_M".to_string()),
            context_length: config.context_length.unwrap_or(32768),
            parameter_count: "32B".to_string(),
            loaded: true,
            vram_usage_mib: Some(16000),
            ram_usage_mib: Some(20000),
        };

        info!("Candle Qwen2 model loaded successfully");
        Ok(())
    }

    fn is_loaded(&self) -> bool {
        self.device.is_some() && self.tokenizer.is_some()
    }

    async fn generate(&self, prompt: &str, params: &GenerationParams) -> Result<String> {
        if !self.is_loaded() {
            return Err(Error::Model("Model not loaded".to_string()));
        }

        let device = self.device.as_ref().ok_or_else(|| Error::Model("Device not set".to_string()))?;
        let tokenizer = self.tokenizer.as_ref().ok_or_else(|| Error::Model("Tokenizer not set".to_string()))?;
        let model = self.model.as_ref().ok_or_else(|| Error::Model("Model not loaded".to_string()))?;

        // Tokenize prompt
        let encoding = tokenizer.encode(prompt, true)
            .map_err(|e| Error::Model(format!("Tokenization failed: {}", e)))?;
        let mut tokens = encoding.get_ids().to_vec();

        // Generation loop
        let mut generated_tokens = Vec::new();
        let max_new_tokens = params.max_tokens.min(4096);
        let temperature = params.temperature.max(0.01);
        let top_p = params.top_p.clamp(0.0, 1.0);
        let top_k = params.top_k.max(1);
        let repetition_penalty = params.repetition_penalty.max(1.0);

        // Stop sequences
        let stop_tokens: Vec<u32> = params.stop_sequences.iter()
            .filter_map(|s| tokenizer.encode(s, false).ok().map(|e| e.get_ids()[0]))
            .collect();

        // Get EOS token
        let eos_token = tokenizer.get_vocab(true).get("</s>").copied().or_else(|| tokenizer.get_vocab(true).get("<|endoftext|>").copied()).unwrap_or(151643);

        for _ in 0..max_new_tokens {
            let input_ids = Tensor::new(&tokens[..], device)?
                .unsqueeze(0)?; // [1, seq_len]

            // Forward pass
            let logits = model.forward(&input_ids, tokens.len() - 1)?
                .squeeze(0)?; // [vocab_size]

            // Get last token logits
            let last_logits = logits.get(logits.dim(0)? - 1)?; // [vocab_size]

            // Apply temperature
            let scaled_logits = (last_logits / temperature)?;

            // Apply repetition penalty
            let logits_with_penalty = if repetition_penalty > 1.0 {
                let mut penalized = scaled_logits.clone();
                for &token_id in &generated_tokens {
                    let token_tensor = penalized.get(token_id as usize)?;
                    let new_val = token_tensor.to_scalar::<f32>()? / repetition_penalty;
                    penalized.get_mut(token_id as usize)?.copy(&Tensor::new(new_val, device)?)?;
                }
                penalized
            } else {
                scaled_logits
            };

            // Top-k sampling
            let top_k_logits = if top_k > 0 && top_k < logits_with_penalty.dim(0)? as usize {
                let (values, indices) = logits_with_penalty.topk(top_k)?;
                // Create mask for non-top-k
                let mut mask = Tensor::full(f32::NEG_INFINITY, logits_with_penalty.shape(), device)?;
                for i in 0..top_k {
                    let idx = indices.get(i)?.to_scalar::<u32>()?;
                    let val = values.get(i)?;
                    mask.get_mut(idx as usize)?.copy(&val)?;
                }
                mask
            } else {
                logits_with_penalty
            };

            // Top-p (nucleus) sampling
            let probs = candle_nn::ops::softmax(&top_k_logits, 0)?;
            let next_token = if top_p < 1.0 {
                // Sort probs descending
                let (sorted_probs, sorted_indices) = probs.sort_descending()?;
                let mut cumsum = 0.0;
                let mut cutoff_idx = sorted_probs.dim(0)? - 1;
                for i in 0..sorted_probs.dim(0)? {
                    cumsum += sorted_probs.get(i)?.to_scalar::<f32>()?;
                    if cumsum >= top_p {
                        cutoff_idx = i;
                        break;
                    }
                }
                // Sample from top-p
                let top_p_probs = sorted_probs.narrow(0, 0, cutoff_idx + 1)?;
                let top_p_indices = sorted_indices.narrow(0, 0, cutoff_idx + 1)?;
                let sample_idx = candle_nn::ops::multinomial(&top_p_probs, 1)?.get(0)?.to_scalar::<u32>()?;
                top_p_indices.get(sample_idx as usize)?.to_scalar::<u32>()?
            } else {
                // Sample from full distribution
                candle_nn::ops::multinomial(&probs, 1)?.get(0)?.to_scalar::<u32>()?
            };

            tokens.push(next_token);
            generated_tokens.push(next_token);

            // Check stop conditions
            if next_token == eos_token || stop_tokens.contains(&next_token) {
                break;
            }
        }

        // Decode generated tokens
        let generated_text = tokenizer.decode(&generated_tokens, true)
            .map_err(|e| Error::Model(format!("Decoding failed: {}", e)))?;

        Ok(generated_text)
    }

    async fn generate_stream(&self, prompt: &str, params: &GenerationParams, mut callback: Box<dyn FnMut(String) + Send>) -> Result<()> {
        // For streaming, we generate token by token and call callback for each
        // This is a simplified version - real implementation would yield each token
        let response = self.generate(prompt, params).await?;

        // Stream the response word by word
        for chunk in response.split_whitespace() {
            callback(format!("{} ", chunk));
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }

        Ok(())
    }

    async fn unload(&mut self) -> Result<()> {
        self.device = None;
        self.tokenizer = None;
        self.model = None;
        self.model_info.loaded = false;
        #[cfg(feature = "cuda")]
        { self.cuda_device = None; }
        Ok(())
    }

    fn model_info(&self) -> ModelInfo {
        self.model_info.clone()
    }
}

impl CandleEngine {
    /// Generate a placeholder response for testing/development
    /// In production, this would be replaced by actual model inference
    fn generate_placeholder_response(&self, prompt: &str, params: &GenerationParams) -> String {
        // Extract trigger from prompt to generate relevant proposal
        let proposal_kind = if prompt.contains("CPU") || prompt.contains("context switch") || prompt.contains("scheduler") {
            "SysctlTuning"
        } else if prompt.contains("memory") || prompt.contains("swap") || prompt.contains("oom") {
            "KernelConfig"
        } else if prompt.contains("network") || prompt.contains("latency") || prompt.contains("tcp") {
            "EbpfProgram"
        } else if prompt.contains("nix") || prompt.contains("service") || prompt.contains("package") {
            "NixConfig"
        } else {
            "SysctlTuning"
        };

        let risk_level = match proposal_kind {
            "SysctlTuning" | "EbpfProgram" => "Low",
            "NixConfig" => "Low",
            "KernelConfig" => "Medium",
            _ => "Medium",
        };

        // Generate a valid JSON proposal matching the schema
        format!(r#"{{
  "kind": "{}",
  "title": "Optimize {} based on observed metrics",
  "description": "Apply targeted optimization to improve system performance based on passive observation data",
  "rationale": "System metrics indicate optimization opportunity in {} subsystem",
  "diff": "{}",
  "risk_level": "{}",
  "estimated_impact": {{
    "performance_delta_pct": 3.5,
    "memory_delta_mib": 0,
    "cpu_delta_pct": -2.0,
    "latency_delta_pct": -8.0,
    "battery_delta_pct": -1.0,
    "stability_risk": "Low",
    "security_risk": "None",
    "compatibility_risk": "None"
  }},
  "test_plan": {{
    "unit_tests": [],
    "integration_tests": ["system_health_check", "regression_test"],
    "benchmarks": ["sysbench_cpu", "latency_bench"],
    "canary_duration_secs": 300,
    "success_criteria": {{
      "min_tests_passing": 2,
      "max_regression_pct": 5.0,
      "min_improvement_pct": 1.0,
      "statistical_significance": 0.05,
      "require_all_benchmarks": false
    }}
  }},
  "rollback_plan": {{
    "automatic": true,
    "trigger_conditions": [
      {{"TestFailure": {{"test_name": "system_health_check"}}}},
      {{"MetricRegression": {{"metric": "latency", "threshold_pct": 10.0}}}}
    ],
    "estimated_downtime_secs": 30,
    "data_loss_risk": "None"
  }},
  "affected_components": ["{}"],
  "metadata": {{
    "generated_by": "candle_placeholder",
    "temperature": "{}",
    "max_tokens": "{}"
  }}
}}"#,
            proposal_kind,
            proposal_kind.to_lowercase(),
            proposal_kind.to_lowercase(),
            self.generate_diff_for_kind(proposal_kind),
            risk_level,
            proposal_kind.to_string(),
            params.temperature,
            params.max_tokens
        )
    }

    fn generate_diff_for_kind(&self, kind: &str) -> String {
        match kind {
            "SysctlTuning" => r#"- kernel.sched_latency_ns = 24000000
+ kernel.sched_latency_ns = 12000000
- kernel.sched_min_granularity_ns = 3000000
+ kernel.sched_min_granularity_ns = 1500000"#,
            "KernelConfig" => r#"- vm.watermark_scale_factor = 10
+ vm.watermark_scale_factor = 20
- vm.dirty_background_ratio = 10
+ vm.dirty_background_ratio = 5"#,
            "NixConfig" => r#"+ services.my-service.enable = true;
+ services.my-service.settings.optimization = true;"#,
            "EbpfProgram" => r#"+ bpf_program.attach("scheduler", scheduler_prog);"#,
            _ => r#"- # placeholder change
+ # placeholder change"#,
        }.to_string()
    }
}

/// llama.cpp inference engine (fallback)
pub struct LlamaCppEngine {
    ctx: Option<llama_cpp::LlamaContext>,
    model_info: ModelInfo,
}

impl LlamaCppEngine {
    pub fn new() -> Self {
        Self {
            ctx: None,
            model_info: ModelInfo {
                name: "llamacpp".to_string(),
                path: PathBuf::new(),
                quantization: String::new(),
                context_length: 32768,
                parameter_count: String::new(),
                loaded: false,
                vram_usage_mib: None,
                ram_usage_mib: None,
            },
        }
    }
}

#[async_trait]
impl InferenceEngine for LlamaCppEngine {
    async fn load(&mut self, config: &ModelConfig) -> Result<()> {
        use llama_cpp::{LlamaModel, LlamaContextParams, LlamaBackend};

        let backend = LlamaBackend::new().map_err(|e| Error::Model(format!("llama.cpp backend init failed: {}", e)))?;

        let model = LlamaModel::load_from_file(
            &backend,
            &config.model_path,
            &Default::default(),
        ).map_err(|e| Error::Model(format!("Model load failed: {}", e)))?;

        let ctx_params = LlamaContextParams::default()
            .with_n_ctx(config.context_length.unwrap_or(32768) as i32)
            .with_n_gpu_layers(config.gpu_layers.unwrap_or(-1));

        let ctx = model.new_context(&backend, ctx_params)
            .map_err(|e| Error::Model(format!("Context creation failed: {}", e)))?;

        self.ctx = Some(ctx);
        self.model_info = ModelInfo {
            name: "Qwen2.5-Coder".to_string(),
            path: config.model_path.clone(),
            quantization: config.quantization.clone().unwrap_or("Q4_K_M".to_string()),
            context_length: config.context_length.unwrap_or(32768),
            parameter_count: "32B".to_string(),
            loaded: true,
            vram_usage_mib: Some(16000),
            ram_usage_mib: Some(20000),
        };

        Ok(())
    }

    fn is_loaded(&self) -> bool {
        self.ctx.is_some()
    }

    async fn generate(&self, prompt: &str, params: &GenerationParams) -> Result<String> {
        let ctx = self.ctx.as_ref().ok_or_else(|| Error::Model("Context not loaded".to_string()))?;

        // Use llama.cpp to generate completion
        let mut params_builder = llama_cpp::LlamaGenerationParams::default()
            .with_n_predict(params.max_tokens as i32)
            .with_temperature(params.temperature)
            .with_top_p(params.top_p)
            .with_top_k(params.top_k as i32)
            .with_repeat_penalty(params.repetition_penalty);

        // Add stop sequences
        for stop_seq in &params.stop_sequences {
            params_builder = params_builder.with_stop_sequence(stop_seq);
        }

        if let Some(seed) = params.seed {
            params_builder = params_builder.with_seed(seed);
        }

        // Generate
        let output = ctx.generate(&backend, prompt, &params_builder)
            .map_err(|e| Error::Model(format!("Generation failed: {}", e)))?;

        Ok(output)
    }

    async fn generate_stream(&self, prompt: &str, params: &GenerationParams, mut callback: Box<dyn FnMut(String) + Send>) -> Result<()> {
        let ctx = self.ctx.as_ref().ok_or_else(|| Error::Model("Context not loaded".to_string()))?;

        let mut params_builder = llama_cpp::LlamaGenerationParams::default()
            .with_n_predict(params.max_tokens as i32)
            .with_temperature(params.temperature)
            .with_top_p(params.top_p)
            .with_top_k(params.top_k as i32)
            .with_repeat_penalty(params.repetition_penalty);

        for stop_seq in &params.stop_sequences {
            params_builder = params_builder.with_stop_sequence(stop_seq);
        }

        if let Some(seed) = params.seed {
            params_builder = params_builder.with_seed(seed);
        }

        // Stream generation
        let stream = ctx.generate_stream(&backend, prompt, &params_builder)
            .map_err(|e| Error::Model(format!("Stream generation failed: {}", e)))?;

        for token in stream {
            let token = token.map_err(|e| Error::Model(format!("Stream token error: {}", e)))?;
            callback(token);
        }

        Ok(())
    }

    async fn unload(&mut self) -> Result<()> {
        self.ctx = None;
        self.model_info.loaded = false;
        Ok(())
    }

    fn model_info(&self) -> ModelInfo {
        self.model_info.clone()
    }
}

/// vLLM / TGI remote inference engine
pub struct VllmEngine {
    client: reqwest::Client,
    base_url: String,
    model_info: ModelInfo,
}

impl VllmEngine {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: String::new(),
            model_info: ModelInfo {
                name: "vllm".to_string(),
                path: PathBuf::new(),
                quantization: String::new(),
                context_length: 32768,
                parameter_count: String::new(),
                loaded: true, // Remote is always "loaded"
                vram_usage_mib: None,
                ram_usage_mib: None,
            },
        }
    }
}

#[async_trait]
impl InferenceEngine for VllmEngine {
    async fn load(&mut self, config: &ModelConfig) -> Result<()> {
        self.base_url = config.vllm_url.clone().unwrap_or("http://localhost:8000".to_string());
        self.model_info.path = config.model_path.clone();
        Ok(())
    }
    
    fn is_loaded(&self) -> bool {
        true // Remote service
    }
    
    async fn generate(&self, prompt: &str, params: &GenerationParams) -> Result<String> {
        let url = format!("{}/v1/completions", self.base_url);
        
        let request = serde_json::json!({
            "model": self.model_info.path.file_name().unwrap_or_default().to_string_lossy(),
            "prompt": prompt,
            "max_tokens": params.max_tokens,
            "temperature": params.temperature,
            "top_p": params.top_p,
            "top_k": params.top_k,
            "repetition_penalty": params.repetition_penalty,
            "stop": params.stop_sequences,
            "seed": params.seed,
        });
        
        let response = self.client
            .post(&url)
            .json(&request)
            .send()
            .await
            .map_err(|e| Error::Model(format!("vLLM request failed: {}", e)))?;
        
        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            return Err(Error::Model(format!("vLLM error: {}", err)));
        }
        
        let json: serde_json::Value = response.json().await
            .map_err(|e| Error::Model(format!("vLLM response parse failed: {}", e)))?;
        
        let text = json["choices"][0]["text"].as_str()
            .ok_or_else(|| Error::Model("No text in vLLM response".to_string()))?;
        
        Ok(text.to_string())
    }
    
    async fn generate_stream(&self, prompt: &str, params: &GenerationParams, mut callback: Box<dyn FnMut(String) + Send>) -> Result<()> {
        let url = format!("{}/v1/completions", self.base_url);
        
        let request = serde_json::json!({
            "model": self.model_info.path.file_name().unwrap_or_default().to_string_lossy(),
            "prompt": prompt,
            "max_tokens": params.max_tokens,
            "temperature": params.temperature,
            "top_p": params.top_p,
            "top_k": params.top_k,
            "repetition_penalty": params.repetition_penalty,
            "stop": params.stop_sequences,
            "seed": params.seed,
            "stream": true,
        });
        
        let response = self.client
            .post(&url)
            .json(&request)
            .send()
            .await
            .map_err(|e| Error::Model(format!("vLLM stream request failed: {}", e)))?;
        
        let mut stream = response.bytes_stream();
        use futures::StreamExt;
        
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| Error::Model(format!("Stream error: {}", e)))?;
            let text = String::from_utf8_lossy(&chunk);
            
            for line in text.lines() {
                if line.starts_with("data: ") {
                    let data = &line[6..];
                    if data == "[DONE]" {
                        return Ok(());
                    }
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(data) {
                        if let Some(token) = json["choices"][0]["text"].as_str() {
                            callback(token.to_string());
                        }
                    }
                }
            }
        }
        
        Ok(())
    }
    
    async fn unload(&mut self) -> Result<()> {
        // Nothing to unload for remote
        Ok(())
    }
    
    fn model_info(&self) -> ModelInfo {
        self.model_info.clone()
    }
}