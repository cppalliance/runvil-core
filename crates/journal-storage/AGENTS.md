# journal-storage

This crate provides shared SQLite locking, writer durability configuration, and immediate write transactions for journal crates. It refuses to own archive identity, schema migrations, or fact semantics. Callers must keep the returned lock handle alive through the final database operation. Every writer connection, including secondary ones, must be configured for writable WAL with full synchronous durability and foreign keys enabled.
