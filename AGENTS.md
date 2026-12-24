# AGENTS.md — rules for PiDF

PiDF is a fork of [storytold/pdfcraft](https://github.com/storytold/pdfcraft), developed independently. The storytold org-wide "house rules" (shared CI, issue claims, pull-request clocks, attribution policy) no longer apply here. What remains are the rules that keep PiDF legally clean, safe for its users and maintainable. They bind every agent and contributor. `CLAUDE.md` imports this file. Section numbers §1–§5 are cited from code comments, so keep them stable.

## Working rules

- **Verify, don't guess.** Open a definition before using it. Confirm a cause in the code, even when someone names a location.
- **Keep fixes narrow and tested.** Fix what was asked, where the bug is, and add a test that fails without the fix.
- **Report only what ran.** Say what you built and tested, and what you could not run.
- **Guards say why.** A check that looks removable says what it prevents. Read that before changing it.
- **Ask first** about: dependencies or assets with a licence outside §1.2, publishing, releases, pushing to `main`, a new remote, secrets, spending money, destructive git, and anything else hard to undo. Otherwise keep working.
- **Keep secrets and personal details out** of the repository, logs and requests.
- **Time goes through `chrono`.** Don't hand-roll calendar conversion.

---

## 1. Asset policy

An **asset** is any non-code material the project includes, ships, embeds, generates for publication or shows in its docs: icons, images, screenshots, logos, fonts, colour profiles and other binary data, sounds, video, committed or published sample documents, and anything rendered from those.

### 1.1 Nothing from Adobe products

- Never use an icon, image, logo, UI graphic, font, stamp, cursor, sample document or other asset from an Adobe product, installer, website, document or package. That includes the fonts Adobe products install (Minion, Myriad, Kozuka, the Adobe CJK families).
  - OFL-1.1 typefaces are allowed whoever designed them (for example Noto CJK and Source Han from their open-source releases), with an `ATTRIBUTION.toml` entry. The copies an Adobe product installs stay banned.
- Never recreate, trace or closely imitate an Adobe icon or graphic. Icons come from Lucide; the visual design is our own.
- Screenshots of Adobe software stay private and local (`plan/acrobat/`, gitignored). Never commit, publish, link or trace them.
- The only Adobe-authored material allowed is this closed list of openly licensed, non-visual data needed for PDF compatibility, each with an `ATTRIBUTION.toml` entry marked `adobe_data = true`:
  - the CMap resources (BSD-3-Clause), bundled in the `hayro-cmap` dependency;
  - the standard-14 font metrics and encoding tables from the PDF specification, in hayro and in our generated table `crates/fonts/src/std14_metrics.rs`.

  Adding to this list needs the owner's explicit approval.

### 1.2 Only open, provable licences

Every asset, and every dependency, uses one of these licences (SPDX identifiers; `deny.toml` checks dependencies, `cargo xtask assets` checks assets):

- ISC, MIT, BSD-2-Clause, BSD-3-Clause, Apache-2.0, Unicode-3.0, OFL-1.1, Ubuntu-font-1.0, Bitstream-Vera;
- CC0-1.0, CC-BY-4.0, CC-BY-SA-4.0;
- public domain;
- contributor-original work, licensed under the project licence (`MIT OR Apache-2.0`).

Anything else is forbidden, including anything whose licence you can't prove from its source: proprietary system fonts, vendor emoji artwork, stock photos, "free for personal use" material, screenshots of other people's software.

Screenshots of PiDF are contributor-original, but everything visible in them must itself be allowed. Never screenshot a document that uses proprietary fonts or images.

### 1.3 Every asset is attributed

- `ATTRIBUTION.toml` is the single source of truth: one entry per asset file (committed, vendored, fetched at build time or bundled through a dependency), with path or URL, title, author, source with version or commit, SPDX licence, licence file, SHA-256 and use. Build inputs such as craft-fonts and craft-i18n are `[[build_input]]` entries.
- `ATTRIBUTION.md` is generated (`cargo xtask assets --write`); never edit it by hand. `NOTICE` keeps the notices the licences require.
- Keep the upstream PdfCraft copyright and attribution (LICENSE files, NOTICE, asset authors). The licences require them.
- `cargo xtask assets` fails on an unlisted asset, a missing or wrong hash, a licence off the allowlist, a missing licence file, or a non-OFL image, icon or font attributed to Adobe.

### 1.4 Fonts

- Don't commit new font files here. The Japanese and other shared faces come from a [craft-fonts](https://github.com/storytold/craft-fonts) checkout, an optional build input: `CRAFT_FONTS_DIR` (set in `.cargo/config.toml` to `craft-fonts/`, overridable from the environment) makes `crates/fonts/build.rs` embed them as `pidf_fonts::CRAFT_FONTS`. Without it PiDF still builds and runs, with no Japanese face. The Latin UI fonts in `assets/fonts/` stay.
- At runtime the app may read fonts installed on the user's machine to draw its own interface: one as the last interface fallback (`crates/ui-egui/src/platform/system_fonts.rs`), and any installed family the user picks as the interface font in Preferences ▸ Appearance (`crates/ui-egui/src/platform/system_fonts/families.rs`, `crates/ui-egui/src/app/installed_fonts.rs`). Only the picked family's name is saved; the list of installed families is never logged or reported. The viewer may also draw a non-embedded Adobe CJK collection font with an installed face, on screen only (`crates/render/src/system_font.rs`, `RenderConfig::on_screen`). None of these is ever embedded, shipped, saved, printed or committed, and `PIDF_SYSTEM_FONTS=0` turns them all off (screenshots set it).

### 1.5 Adding or changing an asset

1. Take it from its original source (the author's repository or release), at a recorded version or commit.
2. Confirm the author isn't Adobe (§1.1) and keep the licence text.
3. Add the file, its licence file and an `ATTRIBUTION.toml` entry, then run `cargo xtask assets --write` and `cargo xtask assets`.
4. If the origin or licence is unclear, don't add it; ask.

If you find an asset that breaks these rules, remove it from the repository and every output, and tell the owner.

---

## 2. Clean-room rules

- Never read, disassemble or copy anything inside an Acrobat install. Behaviour comes only from public specifications (ISO 32000-2, the Arlington model), public documentation and black-box observation with synthetic files.
- Never copy GPL/AGPL code. Copyleft tools may run only as external processes (oracles).
- Don't commit large binary fixtures; fetch them pinned by commit and SHA-256.

## 3. Automation and the control channels

- **Opt-in only.** The MCP server runs only when someone launches `pidf-cli mcp`; never start it, register it or listen on a port by default. The UI control channel runs only with `--control <file>`, binds to loopback, uses a fresh random token per launch kept in an owner-only file (`pidf_platform::owner_only`), and never logs the token. Any future network transport is off by default, loopback-only and token-authenticated.
- **Safe by default.** Tools never discard unsaved work silently, write atomically, honour `--root`, and return errors an agent can act on.
- **Headless where it's cheap.** Prefer exposing a feature as an engine API with a tool in `crates/automation` (see its README, "Adding a tool"). It's encouraged, not required to call a feature done.
- **Parity entries are optional.** `parity/acrobat-features.toml` is kept, and `cargo xtask parity` still checks any `shipped` claim, but new features don't need an entry.
- **Use it to test.** Drive the engine with `pidf-cli run --script` or the MCP tools and look at `page_render` output. For UI changes, launch with `--control` and use `pidf-cli ui` (`inspect`, `click`, `screenshot`).

## 4. Never crash

PiDF opens files from strangers. A malformed PDF, a bad argument, a corrupt settings file or a full disk must give an error someone can act on, never a crash or lost work. Fix a crash before building on top of it.

- Non-test code returns errors with `Result` and `?`. Lenient readers fall back and record the repair.
- No `unwrap`, `expect`, `panic!`, `unreachable!`, `todo!` or `unimplemented!` outside tests, unless provably infallible with a comment saying why. Crates carry `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]`; new crates start with it.
- No `unsafe` (`unsafe_code = "forbid"`); use a maintained safe wrapper crate.
- Treat every number from input as hostile: `get()` instead of indexing, char-boundary string slicing, checked arithmetic, no division by zero or NaN casts, capped allocations.
- Bound recursion with seen-sets or depth limits.
- Handle lock poisoning. Keep the `catch_unwind` guards around untrusted-document code, commands and import/export, and keep `panic = "unwind"`.
- Every crash fix comes with a small synthetic test that panicked before the fix. Fuzzer findings (`cargo xtask fuzz`, kept in `fuzz-out/`) become such tests.

## 5. Architecture, fidelity and gates

- **Layering.** Nothing below L7 depends on egui/winit/eframe/rfd; `cos`, `filters`, `crypt` and `arlington` stay standalone (`cargo xtask layers`).
- **Page input.** Page modules read the pointer through `PagePointer`, claim the cursor through `view.cursor.claim`, act on presses only through the router's `Hit`, and read keys and clipboard events through `PageKeys` (all in `crates/ui-egui/src/canvas/`). Tests in `page_pointer::tests` enforce each; `NOT_PAGE_KEYS` lists the justified exceptions. Change a rule only together with its test.
- **Fidelity.** The PDF object graph is the model. Preserve unknown data, save incrementally unless a full rewrite is needed, and never drop or repair data without recording it.
- **Fonts.** Code using `pidf_fonts::CRAFT_FONTS` must work when it's empty.
- **Gates before a commit:** `cargo fmt --check`, `cargo clippy -p <crate> --all-targets -- -D warnings` and `cargo test -p <crate>` for the crates you touched, `cargo xtask layers`, `cargo xtask assets`, and `cargo xtask wasm` (keep the web build working). New workspace crates set `workspace = true` under `[lints]`.
- **Running it.** `cargo run -p pidf -- <file.pdf>` opens the app; `pidf-cli run` drives the engine headlessly.
- `plan/` is an optional gitignored notebook; don't ask for it. Public status lives in `ROADMAP.md`, `docs/gaps.md` and `docs/roadmap.md`.

## Git and CI

- `main` changes through a pull request unless the owner says otherwise.
- PiDF owns its CI. Workflows may keep calling `storytold/craft-common-actions` or run their own jobs. Change CI in its own pull request, not mixed into a feature or fix.
