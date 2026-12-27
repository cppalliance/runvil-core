# Runvil Keys

**Settings are recoverable; secrets must remain protected.**

Optimize for simplicity in the common case. Make exceptional failures understandable and recoverable. If users can reset and reapply a setting, prefer a clear error and a simple reset over complex recovery machinery.

Validate before writing, replace the vault file atomically, and keep secrets out of diagnostics. Require explicit approval before sending an existing credential to a different destination.
