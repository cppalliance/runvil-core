# runvil-types

- Consumers must declare a direct dependency on `runvil-types` and import its public items by their original names from `runvil_types`, for example `use runvil_types::{Error, ModelId};`.
- Only `runvil-types` itself may re-export these items from private modules at its crate root. Other crates must not re-export them, even under another name.
