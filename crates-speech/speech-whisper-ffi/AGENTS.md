# speech-whisper-ffi

Loads the packaged whisper.cpp shared library at runtime and wraps its C API safely. It owns no asset verification, model downloading, or worker scheduling. Unsafe code stays confined to this boundary, and each native handle frees its resource once through reference-counted library ownership. Voice activity detection must stay on one CPU thread because requesting GPU can abort CUDA builds.
