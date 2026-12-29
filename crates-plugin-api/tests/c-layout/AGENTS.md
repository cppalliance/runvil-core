# c-layout

Verifies the generated C header against the Rust mirror using real C and C++ compilers. It refuses to generate the header or own runtime Plugin behavior. Every size, offset, and constant must agree across C, C++, and Rust. The C and Rust tables must stay aligned whenever the contract changes.
