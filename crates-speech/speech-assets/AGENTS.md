# speech-assets

Downloads, verifies, and installs the pinned speech runtime library, speech models, and voice activity detector into a local cache. It forbids unsafe code and refuses to load libraries or run inference. Every published download must match its release digest, including after a resumed partial transfer. Cross-process advisory locks coordinate cache writers, and callers receive the full runtime directory including sibling libraries.
