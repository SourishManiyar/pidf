# PiDF patches to hayro-postscript 0.1.0

Upstream: hayro-postscript 0.1.0 from crates.io, upstream commit `a2354aebaf86f5ab13e5fd6b6b0521306488bf9d`. Licence: Apache-2.0 OR MIT (upstream licence files kept unchanged).
Each patch is numbered here as in its `PiDF patch (N)` source marker; comments elsewhere cite
them as "hayro-postscript patch (N)". Moved verbatim from `vendor/README.md` on 2026-12-21.

## Patches

(1) the token scanner's `object::read` skips `<<` and `>>` in a loop; it called itself once per delimiter, so a CMap stream holding a long run of `<` or `>` overflowed the stack and aborted the process (from storytold/craft-libs#263);
(2) `Scanner::parse_object_or_skip`: after an object that can't be read, the scanner reads on from where the failed read stopped, or from one byte past where its token starts (after whitespace and comments) when it read nothing, so a caller can read on, one failure per unreadable token, and the data is read about once; a number that can't be read goes to the end of its token, so `1beginbfchar` is not read as `beginbfchar` (hayro-cmap patch 3)

## Tests

(1) `hayro-postscript::object::tests::long_open_dict_run_does_not_overflow`, `long_close_dict_run_does_not_overflow`, `dict_delimiters_are_skipped`, `nested_dict_delimiters_are_skipped`;
(2) `hayro-postscript::tests::{parse_object_or_skip_steps_over_an_unreadable_token, parse_object_or_skip_skips_the_rest_of_an_unreadable_number, parse_object_or_skip_does_not_read_a_failed_read_again, parse_object_or_skip_stays_at_the_end}`, `raster::tests::a_to_unicode_cmap_reads_its_mappings_past_a_token_it_cannot_parse` (pidf-render)

## Notes

`hayro-postscript` is the crates.io 0.1.0 package plus patches (1) and (2). The local Cargo
registry cache metadata for that package (`.cargo_vcs_info.json`) records upstream
VCS commit `a2354aebaf86f5ab13e5fd6b6b0521306488bf9d`. The registry copy and this vendored tree's
source files differ only in `src/object.rs` (patch 1) and `src/lib.rs` (patch 2); the vendored tree
omits the registry dotfiles `.cargo_vcs_info.json` and `.cargo-ok`, so the upstream
commit is recorded here.
