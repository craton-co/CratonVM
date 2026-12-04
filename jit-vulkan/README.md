# CratonVM Vulkan backend

Optional GPU kernel lowering for the [CratonVM workspace](https://github.com/craton-co/CVM):
renders the kernel instruction list as binary SPIR-V 1.3 in pure Rust, with no
Vulkan SDK, `glslc` or `shaderc` at build time.
This crate is experimental and withheld from crates.io publication.

See the [Vulkan reference](../docs/gpu/vulkan-backend.md) for the runtime, hardware,
and validation requirements. A host-only build does not establish device execution.

Owned and maintained by [Craton Software Company](https://craton.com.ar).
Licensed under Business Source License 1.1 (BUSL-1.1), converting to GPL version 2 only with the Classpath Exception 2.0 four years after each release version;
see LICENSE, NOTICE, and THIRD-PARTY-NOTICES.md in this package.
