# agent-auth

Handles credential verification, model discovery, OAuth login, and the local credentials console. It refuses to own credential persistence format or CLI parsing. Secrets and role settings never land as plaintext files in the home directory. Status and loopback responses expose only masked hints and source metadata.
