//! Served context (stub, filled by a later task): will hold how the daemon learns the context
//! a local server really serves (Ollama's `/api/ps` `context_length`, llama.cpp's `/props`
//! `n_ctx`), so the up-front prompt limit becomes `min(configured, served)`, and the check
//! that flags an answer whose input tokens suggest the server truncated the prompt.
//! Idea from jcode (MIT, (c) 2025 Jeremy Huang).
