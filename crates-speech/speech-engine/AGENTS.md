# speech-engine

Runs backend-neutral speech decoding on dedicated worker threads and classifies streaming audio chunk by chunk. It owns no session, prompt, transcript, or backend-specific FFI state. Blocking decoders stay on their owning threads without retaining request state between jobs, while detectors may keep stream state. A startup timeout only reports a missed deadline rather than cancelling construction, and dropping the handle detaches workers instead of joining them.
