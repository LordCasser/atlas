//! Extraction layer: tree-sitter AST parsing with slot-based language frontends.
//!
//! Architecture:
//! - `LanguageFrontend` — slot-based per-language interface
//! - `FrontendParts` — named slot bundle for constructing a `LanguageFrontend`
//! - `LanguageRegistry` — loads and caches tree-sitter grammars for enabled languages
//! - `extract` — main extraction pipeline (parses source, runs queries, normalizes into FileFacts)
//! - `semantic_binder` — extraction-time source ownership and scope binding (wraps SymbolRegistry)
//! - `worker` — managed extraction with timeout, panic isolation, and error reporting (ParseWorkerPool)
//! - `callsite_spec` — per-language callsite extraction interface
//!
//! Extraction never writes final edges — that's the resolver's job.

mod call_outputs;
mod call_results;
pub mod callsite_spec;
pub mod cancel;
mod cfg_builder;
pub mod cpp_annotations;
pub mod cpp_expressions;
#[cfg(feature = "cpp")]
mod cpp_initialization;
pub mod cpp_member_macros;
mod dataflow_builder;
pub mod error;
mod extract;
pub(crate) mod extraction_ctx;
pub mod extraction_pool;
pub mod frontend;
mod grammar;
pub(crate) mod languages;
mod lexical_binder;
pub mod mode;
pub mod post_extract;
mod query_helpers;
mod reaching_defs;
mod scope_tree;
mod semantic_binder;
mod symbol_registry;
mod worker;

pub use call_outputs::is_cpp_reference_parameter;
pub use callsite_spec::{
    CallKind, CallsiteExtractorSpec, CallsiteParts, GenericCallsiteExtractor, c_callsite_extractor,
    cangjie_callsite_extractor, java_callsite_extractor, python_callsite_extractor,
    ts_callsite_extractor,
};
pub use cancel::CancelCheck;
pub use cfg_builder::{CfgBuilder, CfgResult};
pub use dataflow_builder::{DataFlowBuilder, DataFlowResult};
pub use error::{ExtractionFailure, ExtractionFailureKind};
pub use extract::{extract_file_with_mode, extract_file_with_policy};
pub use extraction_pool::{EXTRACTION_POOL, EXTRACTION_STACK_SIZE, extraction_pool};
pub use frontend::{
    FrontendParts, ImportExtractorSpec, LanguageFrontend, LexicalBindingSpec, ParserSpec,
    ReferenceExtractorSpec, ScopeExtractorSpec, SymbolExtractorSpec,
};
pub use grammar::LanguageRegistry;
#[cfg(feature = "cpp")]
pub use languages::cpp::templates::template_call as cpp_template_call;
pub use languages::{available_languages, create_frontend};
pub use lexical_binder::{LexicalBinder, LexicalBindingResult};
pub use mode::{ExtractionMode, parse_analysis_mode};
pub use post_extract::{
    AugmentResult, LinuxAugmenter, PostExtractPolicy, apply_post_extract_hooks,
    apply_post_extract_hooks_with_policy,
};
pub use reaching_defs::UseDefResult;
pub use scope_tree::build_scope_tree;
pub use semantic_binder::SemanticBinder;
pub use symbol_registry::{SymbolRegistry, all_edge_sources_known, all_reference_sources_known};
pub use worker::{ParseWorkerPool, WorkerConfig};
