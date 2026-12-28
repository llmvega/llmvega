//! Shared types for every LLMVega component.
//!
//! - [`ir`] is the provider-neutral internal representation of a model call (ARCHITECTURE.md §5.2).
//! - [`error`] is the error taxonomy every provider error is classified into.
//! - [`wire`] holds codecs between the IR and public wire formats (OpenAI Chat Completions, …).

pub mod embeddings;
pub mod error;
pub mod error_reference;
pub mod ir;
pub mod rerank;
pub mod wire;

pub use embeddings::{EmbeddingInput, EmbeddingOutput, EmbeddingRequest, EmbeddingVector};
pub use error::{ErrorKind, ErrorOrigin, LvError};
pub use ir::*;
pub use rerank::{RerankOutput, RerankRequest, RerankResult};
