# Roadmap

What this fork works on next, most important first. The release writer keeps it current; people change the order. Upstream's own list is larp's backlog (`#2714` on larpcity/larp); an item here names its row there when there is one, and work that upstream already has an open PR for waits for that PR.

## Now

1. **Missing textures: title view slots past the host heap.** At start the log warns that the title's view slots past 606,782 read a null slot (1,245,184 asked). Anything the title puts past that slot draws without its texture. Find why the host heap ends there, whether the title really uses those slots in play, and what reading them costs. Matches the "textures go black, flicker or vanish" row (F16) and "characters, materials and scene-specific rendering" (F22).
2. **GPU time in busy scenes on 8 GB cards.** On an 8 GB card the graphics card is the limit (85-97% busy), at 20-30 fps in busy scenes, with the processor's share of a frame only 2-7 ms. Measure which passes cost most (a frame capture with PIX), then lower the cost of the worst without changing the picture. Matches F11 (low frame rate, CPU-bound or VRAM-overcommitted).
3. **8 GB card memory.** Card memory runs at 6.0 of 6.6 GB at 1080p. Upstream has two competing pager policies (PRs `#2411` and `#2689`, row F11's notes); measure both on the same save on an 8 GB station before writing a third.

## Next

- In-play pipeline hitches on warm starts (F9): measure `LARP_KEEP_WORLD_LOAD=1` and the drawn-pipeline residency on a fixed route.
- Visual faults seen in play (F15 shadows, F18 water and reflections, F19 ghosting): each needs a reproduction first.

## Done

Nothing yet.
