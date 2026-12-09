//! Planner: LLM + RAG for proposal generation

pub mod model;
pub mod rag;
pub mod prompts;
pub mod planner;

pub use planner::{Planner, PlannerContext, PlannerConfig};
pub use model::{InferenceEngine, ModelManager, CandleEngine, LlamaCppEngine, ModelVariant, HardwareInfo};
pub use rag::{RagIndex, RagQuery, RagChunk, Embedder, PoolingStrategy};