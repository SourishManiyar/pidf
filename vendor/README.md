# Vendored crates

Permissively licensed crates PiDF carries with small patches, as root `[patch.crates-io]` path
entries (edit-session is a path dependency). Each directory keeps the upstream licence files
unchanged. Every patch is marked `PiDF patch` in the source, is covered by a PiDF test, and should
be proposed upstream. Remove a vendored copy once upstream releases its fixes. Vendoring copyleft
code is never allowed (plan/adr/0001). hayro is the bootstrap renderer and lopdf the bootstrap
inspector (ADR-0004); M2.6 replaces them with our own devices and `cos`/`model`.

Each patched crate has a `PATCHES.md` ledger: every patch numbered as in its `PiDF patch (N)`
marker, the tests that cover it, and notes. Code comments cite these numbers as
"hayro-interpret patch (49)" and the like.

## edit-session

Document Properties uses the dependency-free draft state machine from
[edit-session 0.1.0-alpha.2](https://github.com/PerchAnton/edit-session/tree/033f7c3a67b825b8f222288788cc61234c0c945d).
The manifest, library, lifecycle tests and both licenses match that revision byte for byte.
The local README links here and rustfmt settings preserve upstream formatting. PiDF owns document identity, permissions and Undo.
Review upstream changes before replacing the snapshot and run the lifecycle and Document Properties tests.

| File | SHA-256 |
| --- | --- |
| [Cargo.toml](edit-session/Cargo.toml) | `19d3c1ee04b087a12975732b76f8c3bb14d2b158ec48dfa4dadc54aa73e964ba` |
| [src/lib.rs](edit-session/src/lib.rs) | `b86bab15e5787bb2442ebf7aa17cadb75d18bbd10f1abd7a870a9a4bb2af66e3` |
| [tests/lifecycle.rs](edit-session/tests/lifecycle.rs) | `34930f3942721491f8c96f251bcdf3304f9eddf39bcf0469334ab66a89c94e2a` |
| [LICENSE-MIT](edit-session/LICENSE-MIT) | `665a942f9317a358930b470ad522a22a58ff6c346db0395463ec84dd3e19d775` |
| [LICENSE-APACHE](edit-session/LICENSE-APACHE) | `cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30` |

## Window stack (winit, egui)

Not vendored. The root manifest pins `winit` 0.30.13 to storytold/winit
`a517b3846ee8457d84ee4975110bfda6797c44dc` and the egui 0.37 crates to storytold/egui
`725a39fca940f77149ffbb9c58eef405a16997bc`. The patch history lives in each fork's `PATCHES.md`:
winit W1–W13 are PiDF's former vendored patches (upstream base `v0.30.13`,
`e9809ef54b18499bb4f2cac945719ecc2a61061b`), and egui E2+E3 are its former egui-wgpu patches
(`surface_fit`, `catch_errors`, `WgpuError::CreateRenderer`). `apps/pidf/tests/vendor_graph.rs`
checks the resolved revisions, and `apps/pidf/src/tests.rs` exercises E2+E3 on a real device.

## Patched crates

| Crate | Version | Licence | What it is | Upstream and notes | `PiDF patch` markers |
|---|---|---|---|---|---|
| [hayro](hayro/PATCHES.md) | 0.7.1 | Apache-2.0 OR MIT | PDF page renderer (with hayro-interpret, the bootstrap renderer, ADR-0004). | upstream commit `1e5b8eb7bfe03afe431ed0bc1d704c9432323ef6`. | 168 |
| [hayro-interpret](hayro-interpret/PATCHES.md) | 0.7.0 | Apache-2.0 OR MIT | PDF content interpreter: fonts, colour, images, text, annotations. | upstream commit `0c98904d2ced8e37b63ed2bd1e60f95bc0c7c774`. Bundles the Foxit standard-14 substitute fonts (`assets/LICENSE_FOXIT`) and a CGATS ICC profile (`assets/CGATS_LICENSE.txt`), each listed in `ATTRIBUTION.toml`. | 484 |
| [hayro-syntax](hayro-syntax/PATCHES.md) | 0.7.2 | Apache-2.0 OR MIT | PDF object parser, filters and decryption under the renderer. | crates.io package. | 228 |
| [hayro-jbig2](hayro-jbig2/PATCHES.md) | 0.3.0 | Apache-2.0 OR MIT | JBIG2 image decoder. | crates.io package. | 83 |
| [hayro-cmap](hayro-cmap/PATCHES.md) | 0.1.0 | Apache-2.0 OR MIT | CMap parser. | crates.io package. Bundles Adobe's CMap resources (`assets/cmaps.brotli`, BSD-3-Clause, `assets/LICENSE.txt`), the `adobe_data` entry AGENTS.md §1.1 allows. | 27 |
| [hayro-postscript](hayro-postscript/PATCHES.md) | 0.1.0 | Apache-2.0 OR MIT | PostScript token scanner used by CMaps. | crates.io package, upstream commit `a2354aebaf86f5ab13e5fd6b6b0521306488bf9d` (from the registry's `.cargo_vcs_info.json`, which the vendored tree omits). | 7 |
| [lopdf](lopdf/PATCHES.md) | 0.45.0 | MIT | PDF object model behind the structure inspector (the bootstrap inspector, ADR-0004). | crates.io package. Remove once the inspector reads `pidf_cos` objects. | 35 |
| [vello_common](vello_common/PATCHES.md) | 0.0.8 | Apache-2.0 OR MIT | Sparse-strip rasteriser core used by hayro. | crates.io package. `assets/probe.png` is listed in `ATTRIBUTION.toml`. | 13 |
| [vello_cpu](vello_cpu/PATCHES.md) | 0.0.8 | Apache-2.0 OR MIT | CPU rasteriser used by hayro. | upstream commit `875f324f21da93019cae9e8e61d4abfd69893206`. | 9 |

Remove each copy once an upstream release carries its patches (see each ledger's Upstream notes).

## KenM76 integration patches

| PR | Vendored change | Regression coverage |
|---|---|---|
| #4841 | Ignore unmatched Q operators at each content-stream floor. | `stray_q_in_a_form`, `redact_after_stray_q_form` |
| #4898 | Preserve non-isolated knockout-group backdrops across blend-mode passes, masks, and shading. | `knockout_backdrop` |
| #4913 | Discard invalid stroke outlines without losing valid path segments. | `stroke_degenerate_cubic` |
| #5178 | Read OpenType-wrapped CFF programs for embedded simple fonts. | `open_type_cff_simple_font` |
| #5199 | Preserve gray under nonseparable Color blending in vello_cpu. | `nonseparable_gray` |
| #5228 | Blend supported isolated DeviceCMYK groups in their ink space. | `raster::tests::isolated_cmyk_groups` |
