# runvil-speech

Coordinates local speech recognition for complete WAV recordings and live dictation sessions. It owns no asset downloads or backend FFI directly and delegates them to sibling speech crates. One prepared instance shares worker threads across clones while each live session owns an independent stream. Callers must drain session events even while paused, and shutdown waits for workers only after draining required completions.
