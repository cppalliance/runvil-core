# plugin-rag

Provides a Plugin for private, run-local document indexing and search with optional local CPU embeddings. It refuses to leak startup credentials into attached Hosts or rerun queries during replay. Ownership is split three ways: the Plugin owns startup prefetch and joins workers before unload, each Host owns its encoder, and each Pack owns its indexes. Model calls return untrusted output while script calls return trusted output.
