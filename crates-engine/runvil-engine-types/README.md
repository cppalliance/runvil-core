# Engine shared vocabulary

This crate defines the Engine's tool catalog, Pack declarations and reserved IDs, chain and task identities for replay, events, untrusted-content guards, and cooperative cancellation. It works independently of any async runtime.

Import shared values directly from `runvil_types`, including tool and Pack IDs, tool descriptions and outputs, models, inference metrics, timestamps, and the universal error.
