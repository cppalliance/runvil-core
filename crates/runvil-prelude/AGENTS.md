# runvil-prelude

This crate defines the VM-independent native prelude contract shared by the Plugin contract, Plugin loader, and Engine. It refuses to depend on any Lua VM, async runtime, or C library. Scalar values preserve exact bit patterns with the reserved field zeroed. Frames forward every operation directly to the underlying implementation without caching or reordering calls.
