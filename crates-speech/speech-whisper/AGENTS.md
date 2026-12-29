# speech-whisper

Adapts the Whisper FFI bindings into the backend-neutral speech decoding and voice activity interfaces. It owns no asset downloading, worker thread scheduling, or session transcript state. All unsafe calls stay in the lower FFI crate rather than here.
