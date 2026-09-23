//! Read-only integration with Codex's local ChatGPT subscription state.
//!
//! Inference uses Rig's direct ChatGPT Responses provider. MiuMiu reads only
//! the access token and account id from Codex's auth file; it never writes or
//! refreshes Codex credentials. The CLI is optional and used only to launch
//! the user's explicit `codex login` setup flow.
//!
//! The implementation was moved to miumiu-contracts (Phase 2) so plugin-config
//! can check Codex login state during config validation without depending on
//! the root package. Re-exported here.

pub use miumiu_contracts::codex::{
    auth_file_path, binary, credentials, load_cached_models, login, models_cache_path,
    parse_cached_models, status, CodexCredentials, CodexStatus,
};
