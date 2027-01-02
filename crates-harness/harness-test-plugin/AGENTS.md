# harness-test-plugin

Exercise the C contract end to end with a dynamic library Plugin. Keep the library dependency-free with private ABI mirrors; only integration tests use the Harness facade. Check the exact contract version and handle ownership on every call without unwinding across the ABI. Free each call's state once and join waking threads before unload.
