# plugin-lexical

Provides a Plugin whose Pack installs a pure, synchronous native Lua prelude for deterministic UTF-8 text processing and ranking. It refuses to expose catalog tools, perform I/O, keep run state, or depend on crates beyond the Plugin SDK at runtime. Every operation uses ordered maps and explicit tie-breakers so results never depend on hash randomization.
