# Third-Party Open-Source Notices (MandroiPlayer Launcher)

## Scope and Explicit Exclusions

- **Own source code**: MandroiPlayer original source code is licensed under the **MIT License** (see repository root `LICENSE` and `MandroiPlayer.app/Contents/Resources/LICENSE`).
- **Covered here**: All third-party Rust normal dependencies resolved for the `aarch64-apple-darwin` release binary (116 locked crates), all 7 embedded assets (4 fonts, 1 eframe icon PNG, 2 GLSL shaders), and the Rust standard library / toolchain notices.
- **Explicitly NOT covered / NOT bundled**: External local developer Android SDK (`adb`, `emulator`), Android ARM64 system images, Google Play Store, Google Play Services (GMS), and host macOS system fonts are **NOT** bundled in `MandroiPlayer.app` or `MandroiPlayer.dmg`, and are NOT covered by MandroiPlayer's MIT license.

## Upstream License Text Gaps (Honest Public Release Blockers)

No copyright holders or license texts were guessed or fabricated. The following upstream crates lack standalone full verbatim license text files at their locked commits and are recorded honestly as public-release blockers:

| Crate | Version | Declared SPDX | Status | Upstream Source | Detail |
|---|---|---|---|---|---|
| `dispatch` | `0.2.0` | `MIT` | `upstream-missing` | https://github.com/SSheldon/rust-dispatch/tree/82d6c7a5b75dc0c71c3f46f87bb6c16a476f7748 | Cargo.toml declares license='MIT' and authors=['Steven Sheldon'], but neither the published .crate archive nor upstream github.com/SSheldon/rust-dispatch (at locked commit 82d6c7a5b75dc0c71c3f46f87bb6c16a476f7748 or default branch) contains any LICENSE or COPYRIGHT file; no text fabricated. |
| `dispatch2` | `0.3.1` | `Zlib OR Apache-2.0 OR MIT` | `upstream-summary-only` | https://github.com/madsmtm/objc2/tree/8852b424193ca41602281b3d7540d7c8ed51e49a | Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without standalone full Zlib/Apache-2.0/MIT text files. |
| `objc2` | `0.6.5` | `MIT` | `upstream-summary-only` | https://github.com/madsmtm/objc2/tree/d7d2fa23ceaa5e6096c923b081040e5d81b3b9df | Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without a standalone full MIT text file. |
| `objc2-app-kit` | `0.3.2` | `Zlib OR Apache-2.0 OR MIT` | `upstream-summary-only` | https://github.com/madsmtm/objc2/tree/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b | Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without standalone full Zlib/Apache-2.0/MIT text files. |
| `objc2-core-foundation` | `0.3.2` | `Zlib OR Apache-2.0 OR MIT` | `upstream-summary-only` | https://github.com/madsmtm/objc2/tree/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b | Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without standalone full Zlib/Apache-2.0/MIT text files. |
| `objc2-core-graphics` | `0.3.2` | `Zlib OR Apache-2.0 OR MIT` | `upstream-summary-only` | https://github.com/madsmtm/objc2/tree/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b | Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without standalone full Zlib/Apache-2.0/MIT text files. |
| `objc2-encode` | `4.1.0` | `MIT` | `upstream-summary-only` | https://github.com/madsmtm/objc2/tree/8d214f5477365ffcbcbb7de058c86ed9a518efb7 | Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without a standalone full MIT text file. |
| `objc2-foundation` | `0.3.2` | `MIT` | `upstream-summary-only` | https://github.com/madsmtm/objc2/tree/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b | Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without a standalone full MIT text file. |

## Embedded Assets (7 Assets in arm64 Release Binary)

| Crate | Version | Asset Path | Kind | SHA-256 | License | Verbatim License File(s) |
|---|---|---|---|---|---|---|
| `epaint_default_fonts` | `0.31.1` | `fonts/Hack-Regular.ttf` | `embedded-font` | `15f55cc0c85a2988d2b4b3a8cdb5d77fdfbaf319e1bb5309d725db9818fb7125` | `MIT AND Bitstream-Vera` | `licenses/47c0cccbeec7e861-Hack-Regular.txt` |
| `epaint_default_fonts` | `0.31.1` | `fonts/emoji-icon-font.ttf` | `embedded-font` | `3a706840d2f888b83c184f7d41900dbaa0151a806c4d130cc88539d53fedef0a` | `MIT` | `licenses/b9d2c1d909aa1499-emoji-icon-font-mit-license.txt` |
| `epaint_default_fonts` | `0.31.1` | `fonts/NotoEmoji-Regular.ttf` | `embedded-font` | `415dc6290378574135b64c808dc640c1df7531973290c4970c51fdeb849cb0c5` | `OFL-1.1` | `licenses/6a73f9541c2de741-OFL.txt` |
| `epaint_default_fonts` | `0.31.1` | `fonts/Ubuntu-Light.ttf` | `embedded-font` | `80307b8da7649aa4ee4d484b232140e3ce1ec0ca093073d3c53c8f5a5ced7a70` | `Ubuntu-font-1.0` | `licenses/2f0015108d68627b-UFL.txt` |
| `eframe` | `0.31.1` | `data/icon.png` | `embedded-icon-png` | `31bbc7de655ccdf16efb6adb9959b5c6b9318befa0cdae88499b072549a55e3f` | `MIT OR Apache-2.0` | `licenses/8173d5c29b4f956d-LICENSE-APACHE`, `licenses/95ca92f5f8ea5231-LICENSE-MIT` |
| `egui_glow` | `0.31.1` | `src/shader/fragment.glsl` | `embedded-shader` | `477c71a2a26bbbf19a1d70f987181ee4f9cdd5b87255b0425236ac5f00821c6f` | `MIT OR Apache-2.0` | `licenses/8173d5c29b4f956d-LICENSE-APACHE`, `licenses/95ca92f5f8ea5231-LICENSE-MIT` |
| `egui_glow` | `0.31.1` | `src/shader/vertex.glsl` | `embedded-shader` | `6277354e9780d0b8e5fa5ba0b5725bff3e00f349f39249e09b914512dfff4c0b` | `MIT OR Apache-2.0` | `licenses/8173d5c29b4f956d-LICENSE-APACHE`, `licenses/95ca92f5f8ea5231-LICENSE-MIT` |

## Rust Standard Library & Toolchain Notices

- **Toolchain**: `rustc 1.96.0 (ac68faa20 2026-05-25)` (commit `ac68faa20c58cbccd01ee7208bf3b6e93a7d7f96`, target `aarch64-apple-darwin`)
- **Linked toolchain rlibs (10)**: `addr2line`, `alloc`, `compiler_builtins`, `core`, `gimli`, `hashbrown`, `object`, `panic_unwind`, `rustc_demangle`, `std`
- **Primary stdlib copyright notice**: `toolchain/COPYRIGHT-library.html` (SHA-256 `78c163fcec50e64bfd85fedb850c273595602fafa2b41f30f75d4e410b80ee83`)
- **Applicable sysroot license texts**: `toolchain/licenses/Apache-2.0.txt`, `toolchain/licenses/BSD-2-Clause.txt`, `toolchain/licenses/LLVM-exception.txt`, `toolchain/licenses/MIT.txt`, `toolchain/licenses/Unicode-3.0.txt`

## Normal Dependencies (116 Locked Crates for `aarch64-apple-darwin`)

- `Cargo.lock` normal-dependencies SHA-256 fingerprint: `46c4e5aba0b354836cd87dc82e39aa5f685ddeca1301236de5d5f4eb212acc29`

| Crate | Version | Declared SPDX | Source | License Status | Verbatim License / Notice Files |
|---|---|---|---|---|---|
| `ab_glyph` | `0.2.33` | `Apache-2.0` | https://github.com/alexheretic/ab-glyph | `crate-verbatim` | `licenses/a6cba85bc92e0cff-LICENSE` (crate-archive) |
| `ab_glyph_rasterizer` | `0.1.10` | `Apache-2.0` | https://github.com/alexheretic/ab-glyph | `crate-verbatim` | `licenses/a6cba85bc92e0cff-LICENSE` (crate-archive) |
| `accesskit` | `0.17.1` | `MIT OR Apache-2.0` | https://github.com/AccessKit/accesskit | `upstream-verbatim` | `licenses/62c7a1e35f564068-LICENSE-APACHE` (upstream-vcs), `licenses/23f18e03dc49df91-LICENSE-MIT` (upstream-vcs), `licenses/845022e0c1db1abb-LICENSE.chromium` (upstream-vcs) |
| `accesskit_consumer` | `0.26.0` | `MIT OR Apache-2.0` | https://github.com/AccessKit/accesskit | `upstream-verbatim` | `licenses/62c7a1e35f564068-LICENSE-APACHE` (upstream-vcs), `licenses/23f18e03dc49df91-LICENSE-MIT` (upstream-vcs), `licenses/845022e0c1db1abb-LICENSE.chromium` (upstream-vcs) |
| `accesskit_macos` | `0.18.1` | `MIT OR Apache-2.0` | https://github.com/AccessKit/accesskit | `upstream-verbatim` | `licenses/62c7a1e35f564068-LICENSE-APACHE` (upstream-vcs), `licenses/23f18e03dc49df91-LICENSE-MIT` (upstream-vcs), `licenses/845022e0c1db1abb-LICENSE.chromium` (upstream-vcs) |
| `accesskit_winit` | `0.23.1` | `Apache-2.0` | https://github.com/AccessKit/accesskit | `upstream-verbatim` | `licenses/62c7a1e35f564068-LICENSE-APACHE` (upstream-vcs), `licenses/845022e0c1db1abb-LICENSE.chromium` (upstream-vcs) |
| `adler2` | `2.0.1` | `0BSD OR MIT OR Apache-2.0` | https://github.com/oyvindln/adler2 | `crate-verbatim` | `licenses/861399f8c21c042b-LICENSE-0BSD` (crate-archive), `licenses/8ada45cd9f843acf-LICENSE-APACHE` (crate-archive), `licenses/23f18e03dc49df91-LICENSE-MIT` (crate-archive) |
| `ahash` | `0.8.17` | `MIT OR Apache-2.0` | https://github.com/tkaitchuck/ahash | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/0444c6991eead682-LICENSE-MIT` (crate-archive) |
| `arboard` | `3.7.0` | `MIT OR Apache-2.0` | https://github.com/1Password/arboard | `crate-verbatim` | `licenses/0d542e0c8804e39a-LICENSE-APACHE.txt` (crate-archive), `licenses/f35468024534e0f4-LICENSE-MIT.txt` (crate-archive) |
| `arrayvec` | `0.7.9` | `MIT OR Apache-2.0` | https://github.com/bluss/arrayvec | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/4da95ec4ecb65b73-LICENSE-MIT` (crate-archive) |
| `bitflags` | `1.3.2` | `MIT/Apache-2.0` | https://github.com/bitflags/bitflags | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/6485b8ed310d3f03-LICENSE-MIT` (crate-archive) |
| `bitflags` | `2.13.2` | `MIT OR Apache-2.0` | https://github.com/bitflags/bitflags | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/6485b8ed310d3f03-LICENSE-MIT` (crate-archive) |
| `block2` | `0.5.1` | `MIT` | https://github.com/madsmtm/objc2 | `upstream-verbatim` | `licenses/e353f37b12aefbb9-LICENSE.txt` (upstream-vcs) |
| `bytemuck` | `1.25.2` | `Zlib OR Apache-2.0 OR MIT` | https://github.com/Lokathor/bytemuck | `crate-verbatim` | `licenses/e3ba223bb1423f0a-LICENSE-APACHE` (crate-archive), `licenses/9df9ba60a11af705-LICENSE-MIT` (crate-archive), `licenses/84b34dd7608f7fb9-LICENSE-ZLIB` (crate-archive) |
| `byteorder-lite` | `0.1.0` | `Unlicense OR MIT` | https://github.com/image-rs/byteorder-lite | `crate-verbatim` | `licenses/0f96a83840e146e4-LICENSE-MIT` (crate-archive), `licenses/7e12e5df4bae12cb-UNLICENSE` (crate-archive) |
| `cfg-if` | `1.0.5` | `MIT OR Apache-2.0` | https://github.com/rust-lang/cfg-if | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/378f5840b258e277-LICENSE-MIT` (crate-archive) |
| `cgl` | `0.3.2` | `MIT / Apache-2.0` | https://github.com/servo/cgl-rs | `crate-verbatim` | `licenses/ec82b96487e9e778-COPYING` (crate-archive), `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/62065228e42caebc-LICENSE-MIT` (crate-archive) |
| `core-foundation` | `0.9.4` | `MIT OR Apache-2.0` | https://github.com/servo/core-foundation-rs | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/62065228e42caebc-LICENSE-MIT` (crate-archive) |
| `core-foundation-sys` | `0.8.7` | `MIT OR Apache-2.0` | https://github.com/servo/core-foundation-rs | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/62065228e42caebc-LICENSE-MIT` (crate-archive) |
| `core-graphics` | `0.23.2` | `MIT OR Apache-2.0` | https://github.com/servo/core-foundation-rs | `crate-verbatim` | `licenses/ec82b96487e9e778-COPYING` (crate-archive), `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/62065228e42caebc-LICENSE-MIT` (crate-archive) |
| `core-graphics-types` | `0.1.3` | `MIT OR Apache-2.0` | https://github.com/servo/core-foundation-rs | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/62065228e42caebc-LICENSE-MIT` (crate-archive) |
| `crc32fast` | `1.5.6` | `MIT OR Apache-2.0` | https://github.com/srijs/rust-crc32fast | `crate-verbatim` | `licenses/c6596eb7be8581c1-LICENSE-APACHE` (crate-archive), `licenses/61d383b05b87d78f-LICENSE-MIT` (crate-archive) |
| `cursor-icon` | `1.2.0` | `MIT OR Apache-2.0 OR Zlib` | https://github.com/rust-windowing/cursor-icon | `crate-verbatim` | `licenses/b59affd015e517ed-LICENSE-APACHE` (crate-archive), `licenses/c138726a726ac37b-LICENSE-MIT` (crate-archive), `licenses/01e533bd94e8f1c3-LICENSE-ZLIB` (crate-archive) |
| `dispatch` | `0.2.0` | `MIT` | https://github.com/SSheldon/rust-dispatch | `upstream-missing` | _NONE (upstream missing; see gaps above)_ |
| `dispatch2` | `0.3.1` | `Zlib OR Apache-2.0 OR MIT` | https://github.com/madsmtm/objc2 | `upstream-summary-only` | `licenses/7f976f7e9cb2d87d-LICENSE.md` (upstream-vcs) |
| `dpi` | `0.1.2` | `Apache-2.0 AND MIT` | https://github.com/rust-windowing/winit | `crate-verbatim` | `licenses/6dc0e068dcf3a5bc-LICENSE` (crate-archive), `licenses/9eff396a99bafd20-LICENSE-LIBM-MIT` (crate-archive) |
| `ecolor` | `0.31.1` | `MIT OR Apache-2.0` | https://github.com/emilk/egui | `upstream-verbatim` | `licenses/8173d5c29b4f956d-LICENSE-APACHE` (upstream-vcs), `licenses/95ca92f5f8ea5231-LICENSE-MIT` (upstream-vcs) |
| `eframe` | `0.31.1` | `MIT OR Apache-2.0` | https://github.com/emilk/egui/tree/master/crates/eframe | `upstream-verbatim` | `licenses/8173d5c29b4f956d-LICENSE-APACHE` (upstream-vcs), `licenses/95ca92f5f8ea5231-LICENSE-MIT` (upstream-vcs) |
| `egui` | `0.31.1` | `MIT OR Apache-2.0` | https://github.com/emilk/egui | `upstream-verbatim` | `licenses/8173d5c29b4f956d-LICENSE-APACHE` (upstream-vcs), `licenses/95ca92f5f8ea5231-LICENSE-MIT` (upstream-vcs) |
| `egui-winit` | `0.31.1` | `MIT OR Apache-2.0` | https://github.com/emilk/egui/tree/master/crates/egui-winit | `upstream-verbatim` | `licenses/8173d5c29b4f956d-LICENSE-APACHE` (upstream-vcs), `licenses/95ca92f5f8ea5231-LICENSE-MIT` (upstream-vcs) |
| `egui_glow` | `0.31.1` | `MIT OR Apache-2.0` | https://github.com/emilk/egui/tree/master/crates/egui_glow | `upstream-verbatim` | `licenses/8173d5c29b4f956d-LICENSE-APACHE` (upstream-vcs), `licenses/95ca92f5f8ea5231-LICENSE-MIT` (upstream-vcs) |
| `emath` | `0.31.1` | `MIT OR Apache-2.0` | https://github.com/emilk/egui/tree/master/crates/emath | `upstream-verbatim` | `licenses/8173d5c29b4f956d-LICENSE-APACHE` (upstream-vcs), `licenses/95ca92f5f8ea5231-LICENSE-MIT` (upstream-vcs) |
| `epaint` | `0.31.1` | `MIT OR Apache-2.0` | https://github.com/emilk/egui/tree/master/crates/epaint | `upstream-verbatim` | `licenses/8173d5c29b4f956d-LICENSE-APACHE` (upstream-vcs), `licenses/95ca92f5f8ea5231-LICENSE-MIT` (upstream-vcs) |
| `epaint_default_fonts` | `0.31.1` | `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0` | https://github.com/emilk/egui/tree/master/crates/epaint_default_fonts | `crate-and-upstream-verbatim` | `licenses/47c0cccbeec7e861-Hack-Regular.txt` (crate-archive), `licenses/6a73f9541c2de741-OFL.txt` (crate-archive), `licenses/2f0015108d68627b-UFL.txt` (crate-archive), `licenses/b9d2c1d909aa1499-emoji-icon-font-mit-license.txt` (crate-archive), `licenses/8173d5c29b4f956d-LICENSE-APACHE` (upstream-vcs), `licenses/95ca92f5f8ea5231-LICENSE-MIT` (upstream-vcs) |
| `fax` | `0.2.7` | `MIT` | https://github.com/pdf-rs/fax | `crate-verbatim` | `licenses/7101390b4c8edd75-LICENSE` (crate-archive) |
| `fdeflate` | `0.3.7` | `MIT OR Apache-2.0` | https://github.com/image-rs/fdeflate | `crate-verbatim` | `licenses/0d542e0c8804e39a-LICENSE-APACHE.txt` (crate-archive), `licenses/c77a4cf9da729987-LICENSE-MIT` (crate-archive) |
| `flate2` | `1.1.11` | `MIT OR Apache-2.0` | https://github.com/rust-lang/flate2-rs | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/025436edff4cfcdd-LICENSE-MIT` (crate-archive) |
| `foldhash` | `0.1.5` | `Zlib` | https://github.com/orlp/foldhash | `crate-verbatim` | `licenses/b1181a40b2a7b25c-LICENSE` (crate-archive) |
| `foreign-types` | `0.5.0` | `MIT/Apache-2.0` | https://github.com/sfackler/foreign-types | `crate-verbatim` | `licenses/c6596eb7be8581c1-LICENSE-APACHE` (crate-archive), `licenses/333ea3aaa3cadb81-LICENSE-MIT` (crate-archive) |
| `foreign-types-shared` | `0.3.1` | `MIT/Apache-2.0` | https://github.com/sfackler/foreign-types | `crate-verbatim` | `licenses/c6596eb7be8581c1-LICENSE-APACHE` (crate-archive), `licenses/333ea3aaa3cadb81-LICENSE-MIT` (crate-archive) |
| `form_urlencoded` | `1.2.3` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/20c7855c364d57ea-LICENSE-MIT` (crate-archive) |
| `glow` | `0.16.0` | `MIT OR Apache-2.0 OR Zlib` | https://github.com/grovesNL/glow | `crate-verbatim` | `licenses/b8601fc79bdf8d80-LICENSE-APACHE` (crate-archive), `licenses/cdbd06e25b8c9c5d-LICENSE-MIT` (crate-archive), `licenses/636f644f1e149eb6-LICENSE-ZLIB` (crate-archive) |
| `glutin` | `0.32.3` | `Apache-2.0` | https://github.com/rust-windowing/glutin | `crate-verbatim` | `licenses/a4445427440043e8-LICENSE` (crate-archive) |
| `glutin-winit` | `0.5.0` | `MIT` | https://github.com/rust-windowing/glutin | `crate-verbatim` | `licenses/d35629aec828ca86-LICENSE` (crate-archive) |
| `half` | `2.7.1` | `MIT OR Apache-2.0` | https://github.com/VoidStarKat/half-rs | `crate-verbatim` | `licenses/a6cba85bc92e0cff-LICENSE` (crate-archive), `licenses/508a77d2e7b51d98-LICENSE-MIT` (crate-archive) |
| `hashbrown` | `0.15.5` | `MIT OR Apache-2.0` | https://github.com/rust-lang/hashbrown | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/ff8f68cb076caf8c-LICENSE-MIT` (crate-archive) |
| `icu_collections` | `2.4.0` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `icu_locale_core` | `2.4.0` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `icu_normalizer` | `2.4.0` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `icu_normalizer_data` | `2.4.0` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `icu_properties` | `2.4.0` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `icu_properties_data` | `2.4.0` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `icu_provider` | `2.4.0` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `idna` | `1.1.0` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url/ | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/b38f11f6096706e6-LICENSE-MIT` (crate-archive) |
| `idna_adapter` | `1.2.2` | `Apache-2.0 OR MIT` | https://github.com/hsivonen/idna_adapter | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/8b43ce8accd61e9d-LICENSE-MIT` (crate-archive) |
| `image` | `0.25.10` | `MIT OR Apache-2.0` | https://github.com/image-rs/image | `crate-verbatim` | `licenses/0d542e0c8804e39a-LICENSE-APACHE.txt` (crate-archive), `licenses/c77a4cf9da729987-LICENSE-MIT` (crate-archive) |
| `immutable-chunkmap` | `2.1.8` | `Apache-2.0 OR MIT` | https://github.com/estokes/immutable-chunkmap | `crate-verbatim` | `licenses/7277e044486d8203-LICENSE-APACHE` (crate-archive), `licenses/267f4a928bb3cf6a-LICENSE-MIT` (crate-archive) |
| `libc` | `0.2.192` | `MIT OR Apache-2.0` | https://github.com/rust-lang/libc | `crate-verbatim` | `licenses/62c7a1e35f564068-LICENSE-APACHE` (crate-archive), `licenses/123a331b5dbf04c3-LICENSE-MIT` (crate-archive) |
| `libloading` | `0.8.9` | `ISC` | https://github.com/nagisa/rust_libloading/ | `crate-verbatim` | `licenses/b29f8b01452350c2-LICENSE` (crate-archive) |
| `litemap` | `0.8.3` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `lock_api` | `0.4.14` | `MIT OR Apache-2.0` | https://github.com/Amanieu/parking_lot | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/c9a75f18b9ab2927-LICENSE-MIT` (crate-archive) |
| `log` | `0.4.35` | `MIT OR Apache-2.0` | https://github.com/rust-lang/log | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/6485b8ed310d3f03-LICENSE-MIT` (crate-archive) |
| `memoffset` | `0.9.1` | `MIT` | https://github.com/Gilnaa/memoffset | `crate-verbatim` | `licenses/3234ac55816264ee-LICENSE` (crate-archive) |
| `miniz_oxide` | `0.8.9` | `MIT OR Zlib OR Apache-2.0` | https://github.com/Frommi/miniz_oxide/tree/master/miniz_oxide | `crate-verbatim` | `licenses/4108245a1f2df9d4-LICENSE` (crate-archive), `licenses/0d542e0c8804e39a-LICENSE-APACHE.txt` (crate-archive), `licenses/799e9ca9d179295e-LICENSE-MIT.md` (crate-archive), `licenses/0a54e647fe541046-LICENSE-ZLIB.md` (crate-archive) |
| `miniz_oxide` | `0.9.1` | `MIT OR Zlib OR Apache-2.0` | https://github.com/Frommi/miniz_oxide/tree/master/miniz_oxide | `crate-verbatim` | `licenses/4108245a1f2df9d4-LICENSE` (crate-archive), `licenses/0d542e0c8804e39a-LICENSE-APACHE.txt` (crate-archive), `licenses/799e9ca9d179295e-LICENSE-MIT.md` (crate-archive), `licenses/0a54e647fe541046-LICENSE-ZLIB.md` (crate-archive) |
| `moxcms` | `0.8.2` | `BSD-3-Clause OR Apache-2.0` | https://github.com/awxkee/moxcms.git | `crate-verbatim` | `licenses/90bf2d659c430451-LICENSE-APACHE.md` (crate-archive), `licenses/2aa92cada6431e75-LICENSE.md` (crate-archive) |
| `nohash-hasher` | `0.2.0` | `Apache-2.0 OR MIT` | https://github.com/paritytech/nohash-hasher | `crate-verbatim` | `licenses/cfc7749b96f63bd3-LICENSE-APACHE` (crate-archive), `licenses/ec353d4fecf7963b-LICENSE-MIT` (crate-archive) |
| `num-traits` | `0.2.19` | `MIT OR Apache-2.0` | https://github.com/rust-num/num-traits | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/6485b8ed310d3f03-LICENSE-MIT` (crate-archive) |
| `objc-sys` | `0.3.5` | `MIT` | https://github.com/madsmtm/objc2 | `upstream-verbatim` | `licenses/e353f37b12aefbb9-LICENSE.txt` (upstream-vcs) |
| `objc2` | `0.5.3` | `MIT` | https://github.com/madsmtm/objc2 | `upstream-verbatim` | `licenses/e353f37b12aefbb9-LICENSE.txt` (upstream-vcs) |
| `objc2` | `0.6.5` | `MIT` | https://github.com/madsmtm/objc2 | `upstream-summary-only` | `licenses/7f976f7e9cb2d87d-LICENSE.md` (upstream-vcs) |
| `objc2-app-kit` | `0.2.2` | `MIT` | https://github.com/madsmtm/objc2 | `upstream-verbatim` | `licenses/e353f37b12aefbb9-LICENSE.txt` (upstream-vcs) |
| `objc2-app-kit` | `0.3.2` | `Zlib OR Apache-2.0 OR MIT` | https://github.com/madsmtm/objc2 | `upstream-summary-only` | `licenses/7f976f7e9cb2d87d-LICENSE.md` (upstream-vcs) |
| `objc2-core-foundation` | `0.3.2` | `Zlib OR Apache-2.0 OR MIT` | https://github.com/madsmtm/objc2 | `upstream-summary-only` | `licenses/7f976f7e9cb2d87d-LICENSE.md` (upstream-vcs) |
| `objc2-core-graphics` | `0.3.2` | `Zlib OR Apache-2.0 OR MIT` | https://github.com/madsmtm/objc2 | `upstream-summary-only` | `licenses/7f976f7e9cb2d87d-LICENSE.md` (upstream-vcs) |
| `objc2-encode` | `4.1.0` | `MIT` | https://github.com/madsmtm/objc2 | `upstream-summary-only` | `licenses/7f976f7e9cb2d87d-LICENSE.md` (upstream-vcs) |
| `objc2-foundation` | `0.2.2` | `MIT` | https://github.com/madsmtm/objc2 | `upstream-verbatim` | `licenses/e353f37b12aefbb9-LICENSE.txt` (upstream-vcs) |
| `objc2-foundation` | `0.3.2` | `MIT` | https://github.com/madsmtm/objc2 | `upstream-summary-only` | `licenses/7f976f7e9cb2d87d-LICENSE.md` (upstream-vcs) |
| `once_cell` | `1.21.4` | `MIT OR Apache-2.0` | https://github.com/matklad/once_cell | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/23f18e03dc49df91-LICENSE-MIT` (crate-archive) |
| `owned_ttf_parser` | `0.25.3` | `Apache-2.0` | https://github.com/alexheretic/owned-ttf-parser | `crate-verbatim` | `licenses/a6cba85bc92e0cff-LICENSE` (crate-archive) |
| `parking_lot` | `0.12.5` | `MIT OR Apache-2.0` | https://github.com/Amanieu/parking_lot | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/c9a75f18b9ab2927-LICENSE-MIT` (crate-archive) |
| `parking_lot_core` | `0.9.12` | `MIT OR Apache-2.0` | https://github.com/Amanieu/parking_lot | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/c9a75f18b9ab2927-LICENSE-MIT` (crate-archive) |
| `percent-encoding` | `2.3.2` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url/ | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/b38f11f6096706e6-LICENSE-MIT` (crate-archive) |
| `pin-project-lite` | `0.2.19` | `Apache-2.0 OR MIT` | https://github.com/taiki-e/pin-project-lite | `crate-verbatim` | `licenses/0d542e0c8804e39a-LICENSE-APACHE.txt` (crate-archive), `licenses/23f18e03dc49df91-LICENSE-MIT` (crate-archive) |
| `png` | `0.18.1` | `MIT OR Apache-2.0` | https://github.com/image-rs/image-png | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/eaf40297c75da471-LICENSE-MIT` (crate-archive) |
| `potential_utf` | `0.1.6` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `profiling` | `1.0.18` | `MIT OR Apache-2.0` | https://github.com/aclysma/profiling | `upstream-verbatim` | `licenses/10d30a673cd5e934-LICENSE-APACHE` (upstream-vcs), `licenses/c8167fdeeed46d3f-LICENSE-MIT` (upstream-vcs) |
| `pxfm` | `0.2.2` | `BSD-3-Clause OR Apache-2.0` | https://github.com/awxkee/pxfm | `crate-verbatim` | `licenses/90bf2d659c430451-LICENSE-APACHE.md` (crate-archive), `licenses/2aa92cada6431e75-LICENSE.md` (crate-archive) |
| `quick-error` | `2.0.1` | `MIT/Apache-2.0` | https://github.com/tailhook/quick-error | `crate-verbatim` | `licenses/c6596eb7be8581c1-LICENSE-APACHE` (crate-archive), `licenses/058f01fe181608d0-LICENSE-MIT` (crate-archive) |
| `raw-window-handle` | `0.6.2` | `MIT OR Apache-2.0 OR Zlib` | https://github.com/rust-windowing/raw-window-handle | `crate-verbatim` | `licenses/0d542e0c8804e39a-LICENSE-APACHE.txt` (crate-archive), `licenses/9c5a80639a57c1c9-LICENSE-MIT.md` (crate-archive), `licenses/ae895c8576e682f3-LICENSE-ZLIB.md` (crate-archive) |
| `scopeguard` | `1.2.0` | `MIT OR Apache-2.0` | https://github.com/bluss/scopeguard | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/fb77f0a9c53e473a-LICENSE-MIT` (crate-archive) |
| `simd-adler32` | `0.3.10` | `MIT` | https://github.com/mcountryman/simd-adler32 | `crate-verbatim` | `licenses/42a35170233e83e1-LICENSE.md` (crate-archive) |
| `smallvec` | `1.16.7` | `MIT OR Apache-2.0` | https://github.com/smallvec/smallvec | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/0b28172679e0009b-LICENSE-MIT` (crate-archive) |
| `smol_str` | `0.2.2` | `MIT OR Apache-2.0` | https://github.com/rust-analyzer/smol_str | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/23f18e03dc49df91-LICENSE-MIT` (crate-archive) |
| `stable_deref_trait` | `1.2.1` | `MIT OR Apache-2.0` | https://github.com/storyyeller/stable_deref_trait | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/5e05b024f653a5ce-LICENSE-MIT` (crate-archive) |
| `static_assertions` | `1.1.0` | `MIT OR Apache-2.0` | https://github.com/nvzqz/static-assertions-rs | `crate-verbatim` | `licenses/cfc7749b96f63bd3-LICENSE-APACHE` (crate-archive), `licenses/ea084a2373ebc1f0-LICENSE-MIT` (crate-archive) |
| `tiff` | `0.11.3` | `MIT` | https://github.com/image-rs/image-tiff | `crate-verbatim` | `licenses/20c097d0de27e2ad-LICENSE` (crate-archive) |
| `tinystr` | `0.8.5` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `tracing` | `0.1.45` | `MIT` | https://github.com/tokio-rs/tracing | `crate-verbatim` | `licenses/898b1ae9821e98da-LICENSE` (crate-archive) |
| `tracing-core` | `0.1.37` | `MIT` | https://github.com/tokio-rs/tracing | `crate-verbatim` | `licenses/898b1ae9821e98da-LICENSE` (crate-archive), `licenses/58545fed1565e42d-LICENSE` (crate-archive) |
| `ttf-parser` | `0.25.1` | `MIT OR Apache-2.0` | https://github.com/harfbuzz/ttf-parser | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/f3c9fe731c701ed7-LICENSE-MIT` (crate-archive) |
| `url` | `2.5.9` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url | `crate-verbatim` | `licenses/a60eea8175145316-LICENSE-APACHE` (crate-archive), `licenses/b38f11f6096706e6-LICENSE-MIT` (crate-archive) |
| `utf8_iter` | `1.1.0` | `Apache-2.0 OR MIT` | https://github.com/hsivonen/utf8_iter | `crate-verbatim` | `licenses/c30152c94a6d75e0-COPYRIGHT` (crate-archive), `licenses/cfc7749b96f63bd3-LICENSE-APACHE` (crate-archive), `licenses/3fa4ca83dcc92378-LICENSE-MIT` (crate-archive) |
| `utf_types` | `1.0.0` | `Apache-2.0 OR MIT` | https://github.com/hsivonen/utf_types | `crate-verbatim` | `licenses/3210be7332b5bdf4-COPYRIGHT` (crate-archive), `licenses/cfc7749b96f63bd3-LICENSE-APACHE` (crate-archive), `licenses/3fa4ca83dcc92378-LICENSE-MIT` (crate-archive) |
| `web-time` | `1.1.0` | `MIT OR Apache-2.0` | https://github.com/daxpedda/web-time | `crate-verbatim` | `licenses/54a744942eb3fa63-LICENSE-APACHE` (crate-archive), `licenses/f428305bbf2e70fb-LICENSE-MIT` (crate-archive) |
| `webbrowser` | `1.2.8` | `MIT OR Apache-2.0` | https://github.com/amodm/webbrowser-rs | `crate-verbatim` | `licenses/b0f7d40eaa9577d9-LICENSE-APACHE` (crate-archive), `licenses/7f0f4f8802c102d3-LICENSE-MIT` (crate-archive) |
| `weezl` | `0.1.12` | `MIT OR Apache-2.0` | https://github.com/image-rs/weezl | `crate-verbatim` | `licenses/769f80b5bcb42ed0-LICENSE-APACHE` (crate-archive), `licenses/573f5227db835cd3-LICENSE-MIT` (crate-archive) |
| `winit` | `0.30.13` | `Apache-2.0` | https://github.com/rust-windowing/winit | `crate-verbatim` | `licenses/6dc0e068dcf3a5bc-LICENSE` (crate-archive) |
| `writeable` | `0.6.4` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `yoke` | `0.8.4` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `zerocopy` | `0.8.66` | `BSD-2-Clause OR Apache-2.0 OR MIT` | https://github.com/google/zerocopy | `crate-verbatim` | `licenses/9d185ac6703c4b04-LICENSE-APACHE` (crate-archive), `licenses/83c1763356e822ad-LICENSE-BSD` (crate-archive), `licenses/1a2f5c12ddc934d5-LICENSE-MIT` (crate-archive) |
| `zerofrom` | `0.1.8` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `zerotrie` | `0.2.5` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `zerovec` | `0.11.9` | `Unicode-3.0` | https://github.com/unicode-org/icu4x | `crate-verbatim` | `licenses/f367c1b8e1aa2624-LICENSE` (crate-archive) |
| `zune-core` | `0.5.5` | `MIT OR Apache-2.0 OR Zlib` | https://github.com/etemesi254/zune-image | `crate-verbatim` | `licenses/c71d239df91726fc-LICENSE-APACHE` (crate-archive), `licenses/d30047bca3b51663-LICENSE-MIT` (crate-archive), `licenses/d201d14804d3bcd3-LICENSE-ZLIB` (crate-archive) |
| `zune-jpeg` | `0.5.17` | `MIT OR Apache-2.0 OR Zlib` | https://github.com/etemesi254/zune-image/tree/dev/crates/zune-jpeg | `crate-verbatim` | `licenses/c71d239df91726fc-LICENSE-APACHE` (crate-archive), `licenses/d30047bca3b51663-LICENSE-MIT` (crate-archive), `licenses/d201d14804d3bcd3-LICENSE-ZLIB` (crate-archive) |
