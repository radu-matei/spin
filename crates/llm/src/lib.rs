use std::{convert::Infallible, io::Write, path::PathBuf, sync::Arc};

use anyhow::Result;
use llm::{
    InferenceError, InferenceFeedback, InferenceParameters, InferenceResponse,
    InferenceSessionConfig, LoadProgress, Model, ModelArchitecture, ModelKVMemoryType,
    ModelParameters, TokenBias,
};

use rand::SeedableRng;
use spin_core::{async_trait, HostComponent};
use spin_world::llm::{self as wasi_llm, Arch};
use tracing::log;

#[derive(Clone)]
pub struct LlmEngine {
    pub registry: PathBuf,
    pub use_gpu: bool,
}

impl LlmEngine {
    pub fn new(registry: PathBuf, use_gpu: bool) -> Self {
        Self { registry, use_gpu }
    }

    async fn run(&mut self, m: wasi_llm::Model, p: wasi_llm::Prompt) -> Result<String> {
        let params = ModelParameters {
            prefer_mmap: true,
            context_size: 2048,
            lora_adapters: None,
            use_gpu: self.use_gpu,
        };

        let now = std::time::Instant::now();
        let mut prev_load_time = now;

        let progress_fn = |progress| match progress {
            LoadProgress::HyperparametersLoaded => {
                log::debug!("Loaded hyperparameters")
            }
            LoadProgress::ContextSize { bytes } => log::debug!(
                "ggml ctx size = {}",
                bytesize::to_string(bytes as u64, false)
            ),
            LoadProgress::LoraApplied { name, source } => {
                log::debug!(
                    "Patched tensor {} via LoRA from '{}'",
                    name,
                    source.file_name().unwrap().to_str().unwrap()
                );
            }
            LoadProgress::TensorLoaded {
                current_tensor,
                tensor_count,
                ..
            } => {
                if prev_load_time.elapsed().as_millis() > 500 {
                    log::debug!("Loaded tensor {}/{tensor_count}", current_tensor + 1,);
                    prev_load_time = std::time::Instant::now();
                }
            }
            LoadProgress::Loaded {
                file_size,
                tensor_count,
            } => {
                log::debug!(
                    "Loaded {tensor_count} tensors ({}) after {}ms",
                    bytesize::to_string(file_size, false),
                    now.elapsed().as_millis()
                );
            }
        };

        let model = llm::load_dynamic(
            Some(from_arch(m.arch)),
            &self.registry.join(&m.name),
            llm::TokenizerSource::Embedded,
            params,
            progress_fn,
        )?;

        let cfg = InferenceSessionConfig {
            memory_k_type: ModelKVMemoryType::Float16,
            memory_v_type: ModelKVMemoryType::Float16,
            use_gpu: self.use_gpu,
        };

        let mut session = Model::start_session(model.as_ref(), cfg);
        let params = InferenceParameters {
            n_threads: 8,
            n_batch: 16,
            sampler: Arc::new(llm::samplers::TopPTopK {
                top_k: 40,
                top_p: 0.95,
                repeat_penalty: 1.30,
                temperature: 0.80,
                bias_tokens: TokenBias::default(),
                repetition_penalty_last_n: 32,
            }),
        };
        let mut rng = rand::rngs::StdRng::from_entropy();

        let mut response = String::new();

        let res = session.infer::<Infallible>(
            model.as_ref(),
            &mut rng,
            &llm::InferenceRequest {
                prompt: p.as_str().into(),
                parameters: &params,
                play_back_previous_tokens: false,
                maximum_token_count: Some(75),
            },
            // OutputRequest
            &mut Default::default(),
            |r| match &r {
                InferenceResponse::InferredToken(t) => {
                    print!("{t}");
                    std::io::stdout().flush().unwrap();
                    response.push_str(t);

                    Ok(InferenceFeedback::Continue)
                }
                _ => Ok(InferenceFeedback::Continue),
            },
        );

        match res {
            Ok(stats) => {
                log::debug!("\n{}\n", stats);
            }
            Err(InferenceError::ContextFull) => {
                log::debug!("Context window full, stopping inference.")
            }
            Err(InferenceError::TokenizationFailed(err)) => {
                log::debug!("A tokenization-related failure occurred: {}", err);
            }
            Err(InferenceError::UserCallback(_)) | Err(InferenceError::EndOfText) => {
                unreachable!("cannot fail")
            }
        }

        Ok(response)
    }
}

#[async_trait]
impl wasi_llm::Host for LlmEngine {
    async fn run(
        &mut self,
        m: wasi_llm::Model,
        p: wasi_llm::Prompt,
    ) -> Result<Result<wasi_llm::InferencingResult, wasi_llm::Error>> {
        log::debug!(
            "Running inference with model '{}' and prompt '{}'",
            m.name,
            p
        );

        let res = self.run(m, p).await.unwrap();
        Ok(Ok(res))
    }

    async fn run_inference(
        &mut self,
        _s: wasi_llm::Session,
        _p: wasi_llm::Prompt,
    ) -> Result<Result<wasi_llm::InferencingResult, wasi_llm::Error>> {
        todo!()
    }

    async fn create_session(
        &mut self,
        _m: wasi_llm::Model,
    ) -> Result<Result<wasi_llm::Session, wasi_llm::Error>> {
        todo!()
    }
}

fn from_arch(a: wasi_llm::Arch) -> ModelArchitecture {
    match a {
        Arch::Bloom => ModelArchitecture::Bloom,
        Arch::Gpt2 => ModelArchitecture::Gpt2,
        Arch::Gptj => ModelArchitecture::GptJ,
        Arch::Gptneox => ModelArchitecture::GptNeoX,
        Arch::Llama => ModelArchitecture::Llama,
        Arch::Mpt => ModelArchitecture::Mpt,
    }
}

pub struct LlmComponent {
    engine: LlmEngine,
}

impl HostComponent for LlmComponent {
    type Data = LlmEngine;

    fn add_to_linker<T: Send>(
        linker: &mut spin_core::Linker<T>,
        get: impl Fn(&mut spin_core::Data<T>) -> &mut Self::Data + Send + Sync + Copy + 'static,
    ) -> anyhow::Result<()> {
        spin_world::llm::add_to_linker(linker, get)
    }

    fn build_data(&self) -> Self::Data {
        self.engine.clone()
    }
}

impl LlmComponent {
    pub fn new(registry: PathBuf, use_gpu: bool) -> Self {
        Self {
            engine: LlmEngine::new(registry, use_gpu),
        }
    }
}
