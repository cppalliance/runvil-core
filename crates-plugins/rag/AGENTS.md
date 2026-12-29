# rag

Provides run-local hybrid retrieval and ranking with replay support and optional local CPU embeddings. Model assets are downloaded and checksum-verified at runtime on a dedicated cancelable worker thread, and the native inference runtime is loaded dynamically rather than linked at build time.
