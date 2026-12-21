# PiDF patches to vello_cpu 0.0.8

Upstream: vello_cpu 0.0.8 from crates.io, upstream commit `875f324f21da93019cae9e8e61d4abfd69893206`. Licence: Apache-2.0 OR MIT (upstream licence files kept unchanged).
Each patch is numbered here as in its `PiDF patch (N)` source marker; comments elsewhere cite
them as "vello_cpu patch (N)". Moved verbatim from `vendor/README.md` on 2026-12-21.

## Patches

(1) the single-threaded dispatcher leaves out a fill, stroke, fast rectangle or layer clip once the scene has no room for one more path's coverage (`StripStorage::room_for_path_within`, vello_common patch 2), records it (`RenderContext::coverage_full`, cleared by `reset`) and can be kept to fewer values (`RenderContext::set_max_coverage`, kept across `reset`). Every path's coverage stays in one buffer until the scene is rasterized, so a page that painted one form 2^22 times over (PDFBOX-5415) grew it past 2^31 values at about 7 GB and panicked in `Strip::new` (`alpha_idx` too large); it now renders what fitted. The multi-threaded dispatcher is unchanged (PiDF renders single-threaded); the backport of linebender/vello#2000 is recorded under the KenM76 integration patches (#5199)

## Tests

(1) `raster::tests::coverage_budget::a_page_past_its_coverage_leaves_the_rest_out_and_says_so` renders a page that fills a circle 2^10 times with the rasterizer kept to 200,000 values, and fails without the dispatcher's check; `strokes_past_the_coverage_are_left_out`, `fast_rectangles_past_the_coverage_are_left_out` and `layer_clips_past_the_coverage_are_left_out` (the last through `RenderContext` directly, as hayro pushes no clipped layers, with the first clip kept below the limit and its pixels checked) each fail without that path's check, and `a_layer_clip_past_the_coverage_is_itself_left_out` fails when the clip is generated without room; vello_cpu's own tests need upstream assets that are not vendored
