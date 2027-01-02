# runvil-prelude

Define native prelude values and frame operations independently of any VM or C library. Leave VM conversions to the Engine and ABI translation to the Plugin loader. Preserve exact scalar bits and zero the reserved field. Forward each operation directly without caching or reordering calls.
